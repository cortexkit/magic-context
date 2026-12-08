import { afterEach, describe, expect, it, mock, spyOn } from "bun:test";
import { createHash } from "node:crypto";
import { readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
	appendCompartments,
	getCompartments,
} from "@magic-context/core/features/magic-context/compartment-storage";
import * as embeddingModule from "@magic-context/core/features/magic-context/memory/embedding";
import {
	__resetProjectIdentityForTests,
	__setProjectIdentityTestHooks,
} from "@magic-context/core/features/magic-context/memory/project-identity";
import {
	__resetMessageIndexAsyncForTests,
	isSessionReconciled,
} from "@magic-context/core/features/magic-context/message-index-async";
import { readEpochFloorSnapshot } from "@magic-context/core/features/magic-context/protection-window";
import { computeHardCacheExpired } from "@magic-context/core/features/magic-context/scheduler";
import { recordSessionProjectIdentity } from "@magic-context/core/features/magic-context/session-project-storage";
import {
	AUTO_SEARCH_DECISION_SOFT_LIMIT,
	acquireWrapupInProgress,
	addNote,
	appendAutoSearchHintDecision,
	appendNoteNudgeAnchor,
	flushAutoSearchHintDecisionRetirement,
	getAutoSearchHintDecisions,
	getChannel1NudgeState,
	getHistorianFailureState,
	getLastNudgeUndropped,
	getNoteNudgeAnchors,
	getOrCreateSessionMeta,
	getPendingOps,
	getPendingPiCompactionMarkerState,
	getTagsBySession,
	hasPiFallbackToolOwnerTags,
	incrementHistorianFailure,
	insertTag,
	queueM0Mutation,
	queuePendingOp,
	recordProtectedTailPublicationFloor,
	setChannel1NudgeState,
	setLastNudgeUndropped,
	setPendingPiCompactionMarkerState,
	updateCavemanDepth,
	updateSessionMeta,
	updateTagDropMode,
	updateTagStatus,
} from "@magic-context/core/features/magic-context/storage";
import { openDatabase } from "@magic-context/core/features/magic-context/storage-db";
import {
	addMergedReasoningStrippedIds,
	DRAIN_WINDOW_MS,
	getEmergencyInputSample,
	getMergedReasoningStrippedIds,
	getOverflowState,
	recordDetectedContextLimit,
	recordOverflowDetected,
	setPersistedNoteNudgeTriggerMessageId,
	thinkingBindingRecoveryFrozenId,
} from "@magic-context/core/features/magic-context/storage-meta-persisted";
import { createTagger } from "@magic-context/core/features/magic-context/tagger";
import {
	createAutoSearchReplayFixture,
	replayHint,
	replayPrompt,
} from "@magic-context/core/hooks/magic-context/auto-search-replay.fixture";
import { autoSearchTestSnapshot } from "@magic-context/core/hooks/magic-context/auto-search-snapshot.fixture";
import * as searchModule from "@magic-context/core/hooks/magic-context/auto-search-worker-client";
import { checkCompartmentTrigger } from "@magic-context/core/hooks/magic-context/compartment-trigger";
import { deriveTriggerBudget } from "@magic-context/core/hooks/magic-context/derive-budgets";
import { resolveExecuteThreshold } from "@magic-context/core/hooks/magic-context/event-resolvers";
import { onNoteTrigger } from "@magic-context/core/hooks/magic-context/note-nudger";
import { withRawMessageProvider } from "@magic-context/core/hooks/magic-context/read-session-chunk";
import * as readSessionFormatting from "@magic-context/core/hooks/magic-context/read-session-formatting";
import { setBootQuietPeriodForTests } from "@magic-context/core/plugin/boot-quiet";
import * as loggerModule from "@magic-context/core/shared/logger";
import { clearModelsDevCache } from "@magic-context/core/shared/models-dev-cache";
import { resolvePromptSurface } from "@magic-context/core/shared/prompt-surface";
import { closeQuietly } from "@magic-context/core/shared/sqlite-helpers";
import type { SubagentRunner } from "@magic-context/core/shared/subagent-runner";
import { tagTranscript } from "@magic-context/core/shared/tag-transcript";
import {
	hostTurn,
	track,
} from "../../plugin/src/features/magic-context/memory/embedding-worker-observer.fixture";
import { isPrefixBoundThinkingModel } from "../../plugin/src/features/magic-context/overflow-detection";
import * as decisionLogs from "../../plugin/src/features/magic-context/transform-decision-log";
import { startSqliteRetryClock } from "../../plugin/src/shared/sqlite-busy-test-support";
import { createTestTempDirFromPath } from "../../plugin/src/shared/test-temp-dir";
import { clearAutoSearchForPiSession } from "./auto-search-pi";
import {
	awaitInFlightHistorians,
	clearContextHandlerSession,
	collectMessageEntryIdsByRef,
	collectMessageEntryIdsStrict,
	consumeDeferredHistoryRefresh,
	consumeDeferredMaterialization,
	consumePendingMaterialization,
	__test as contextHandlerInternals,
	hasPendingMaterialization,
	piVariantChangeBustsProviderCache,
	recordPiLiveModel,
	registerPiContextHandler as registerPiContextHandlerImpl,
	resolvePiHistorianTriggerInputs,
	signalPiDeferredHistoryRefresh,
	signalPiDeferredMaterialization,
	signalPiHistoryRefresh,
	signalPiPendingMaterialization,
	trackSessionForProject,
} from "./context-handler";
import {
	getPiChannel1Baseline,
	maybeChannel1ReminderForToolResult,
	setPiChannel1Baseline,
} from "./ctx-reduce-nudge-pi";
import {
	injectM0M1Pi,
	materializeM0Pi,
	mustMaterializePi,
} from "./inject-compartments-pi";
import { PI_CONTEXT_BUDGET } from "./pi-context-budget";
import * as piHistorian from "./pi-historian-runner";
import {
	classifyPiOutgoingFit,
	estimatePiOutgoingInputTokens,
} from "./pi-raw-fallback";
import { observePiPublicationForTest } from "./publication-observer-fixture.test";
import { capturePiServedArray } from "./served-array-ledger";
import {
	assistantMessage,
	assistantToolCall,
	createFakePi,
	createTestDb,
	fakeContext,
	textOf,
	toolResultMessage,
	userMessage,
} from "./test-utils.test";
import { createCtxReduceTool } from "./tools/ctx-reduce";
import { createPiTranscript } from "./transcript-pi";

describe("pi auto-search served decisions", () => {
	function setup(label: string, enabled = true) {
		const fixture = createAutoSearchReplayFixture("pi", label);
		const snapshot = spyOn(
			embeddingModule,
			"getProjectEmbeddingSnapshot",
		).mockImplementation(autoSearchTestSnapshot);
		const search = spyOn(searchModule, "searchAutoHint").mockResolvedValue([
			replayHint,
		]);
		const fake = createFakePi();
		registerPiContextHandler(fake.pi as never, {
			db: fixture.db,
			protectedTags: 0,
			injection: { injectionBudgetTokens: 8000, injectDocs: false },
			autoSearch: { enabled, scoreThreshold: 0.6, minPromptChars: 12 },
		});
		const handler = fake.handlers.get("context");
		if (!handler) throw new Error("context handler was not registered");
		return {
			...fixture,
			search,
			async invoke(id: string, busting = false) {
				const messages = [userMessage(replayPrompt, 1)];
				const ctx = {
					...fakeContext(fixture.sessionId, fixture.directory, [id], messages),
					model: {
						provider: "anthropic",
						id: busting ? "other" : "claude",
						contextWindow: 128000,
					},
					getContextUsage: () => ({
						tokens: busting ? 80000 : 20000,
						percent: busting ? 80 : 20,
						contextWindow: 128000,
					}),
				};
				const result = (await handler({ messages } as never, ctx as never)) as
					| { messages?: typeof messages }
					| undefined;
				const served = (result?.messages ?? messages).at(-1);
				expect(served?.role).toBe("user");
				return JSON.stringify(served);
			},
			close() {
				search.mockRestore();
				snapshot.mockRestore();
				clearContextHandlerSession(fixture.sessionId);
				fixture.close();
			},
		};
	}

	it("full host processor logs a disabled auto-search turn without searching", async () => {
		const fixture = setup("disabled-logging", false);
		const log = spyOn(loggerModule, "sessionLog");
		try {
			const first = await fixture.invoke("disabled");
			expect(await fixture.invoke("disabled")).toBe(first);
			expect(fixture.search).not.toHaveBeenCalled();
			expect(
				log.mock.calls.filter(([, line]) =>
					line.includes("auto-search: decision outcome=disabled"),
				),
			).toHaveLength(1);
			expect(getAutoSearchHintDecisions(fixture.db, fixture.sessionId)).toEqual(
				[],
			);
		} finally {
			log.mockRestore();
			fixture.close();
		}
	});

	it("full host processor cannot retry a served search exception", async () => {
		const fixture = setup("host-exception");
		fixture.search.mockImplementationOnce(async () => {
			throw new Error("transient host-search failure");
		});
		try {
			const first = await fixture.invoke("u1");
			expect(first).not.toContain("<ctx-search-hint>");
			expect(fixture.search).toHaveBeenCalledTimes(1);
			const second = await fixture.invoke("u1");
			expect(second).toBe(first);
			expect(fixture.search).toHaveBeenCalledTimes(1);
		} finally {
			fixture.close();
		}
	});

	it("full host processor preserves a served hint when a truncated branch is restored", async () => {
		const fixture = setup("host-restore");
		try {
			const first = await fixture.invoke("u1");
			expect(first).toContain("Independent search-only hint");
			await fixture.invoke("u2", true);
			expect(
				getOrCreateSessionMeta(fixture.db, fixture.sessionId).cachedM0ModelKey,
			).toBe("anthropic/other");
			const retained = getAutoSearchHintDecisions(
				fixture.db,
				fixture.sessionId,
			);
			expect(retained.some((decision) => decision.messageId === "u1")).toBe(
				true,
			);
			fixture.search.mockResolvedValue([
				{ ...replayHint, memoryId: 9001, content: "Recomputed changed hint" },
			]);
			const restored = await fixture.invoke("u1");
			expect(restored).toBe(first);
			expect(restored).not.toContain("Recomputed changed hint");
			expect(fixture.search).toHaveBeenCalledTimes(2);
		} finally {
			fixture.close();
		}
	});

	it("busting host flushes retirement staged by a prior cached cut", async () => {
		const fixture = setup("staged-retirement");
		try {
			expect(await fixture.invoke("u1")).toContain(
				"Independent search-only hint",
			);
			appendCompartments(fixture.db, fixture.sessionId, [
				{
					sequence: 0,
					startMessage: 0,
					endMessage: 0,
					startMessageId: "u1",
					endMessageId: "u1",
					title: "Covered",
					content: "Earlier question was answered.",
				},
			]);
			const state = { sessionId: fixture.sessionId, injectDocs: false };
			materializeM0Pi(state, fixture.db);
			const live = [userMessage(replayPrompt, 1), userMessage(replayPrompt, 2)];
			expect(
				injectM0M1Pi(state, fixture.db, live, ["u1", "u2"], false)
					.skippedVisibleMessages,
			).toBe(1);
			expect(
				getAutoSearchHintDecisions(fixture.db, fixture.sessionId).some(
					(entry) => entry.messageId === "u1",
				),
			).toBe(true);
			await fixture.invoke("u2", true);
			expect(
				getAutoSearchHintDecisions(fixture.db, fixture.sessionId).some(
					(entry) => entry.messageId === "u1",
				),
			).toBe(false);
		} finally {
			fixture.close();
		}
	});

	it("ordinary pass preserves visible user bytes at the omission cap boundary", async () => {
		const db = createTestDb();
		const sessionId = "pi-visible-cap-boundary";
		const visibleIds = Array.from(
			{ length: AUTO_SEARCH_DECISION_SOFT_LIMIT + 2 },
			(_, index) => `visible-${index}`,
		);
		const fake = createFakePi();
		registerPiContextHandler(fake.pi as never, { db, protectedTags: 0 });
		const handler = fake.handlers.get("context");
		if (!handler) throw new Error("context handler was not registered");
		const serve = async () => {
			const messages = visibleIds.map((_, index) =>
				userMessage(replayPrompt, index + 1),
			);
			const result = (await handler(
				{ messages } as never,
				fakeContext(sessionId, process.cwd(), visibleIds, messages) as never,
			)) as { messages?: typeof messages } | undefined;
			return JSON.stringify(result?.messages ?? messages);
		};
		try {
			for (const [index, messageId] of visibleIds.entries())
				appendAutoSearchHintDecision(
					db,
					sessionId,
					index === 0
						? {
								messageId,
								decision: "hint",
								text: "\n\n<ctx-search-hint>stable cap-boundary hint</ctx-search-hint>",
							}
						: { messageId, decision: "no-hint", reason: "error" },
				);
			const first = await serve();
			expect(first).toContain("stable cap-boundary hint");
			const retired = flushAutoSearchHintDecisionRetirement(
				db,
				sessionId,
				new Set(visibleIds),
			);
			expect(await serve()).toBe(first);
			expect(retired).toBe(0);
			expect(getAutoSearchHintDecisions(db, sessionId)).toHaveLength(
				visibleIds.length,
			);
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	}, 30000);
});

it("Pi spent drain budget prevents historian startup, preserves served bytes, and resumes asynchronously at reset", async () => {
	const db = createTestDb();
	const sessionId = "ses-pi-spent-drain-hot-path";
	const fake = createFakePi();
	const start = spyOn(piHistorian, "runPiHistorian").mockImplementation(
		async () => {},
	);
	const logger = await import("@magic-context/core/shared/logger");
	const log = spyOn(logger, "sessionLog");
	try {
		updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });
		registerPiContextHandler(fake.pi as never, {
			db,
			protectedTags: 0,
			historian: {
				runner: {
					harness: "pi",
					run: mock(async () => ({
						ok: true,
						assistantText: "",
						durationMs: 1,
					})),
				} as unknown as SubagentRunner,
				model: "test/historian",
				historianChunkTokens: 20_000,
				executeThresholdPercentage: 80,
				protectedTags: 0,
			},
		});
		const handler = fake.handlers.get("context") as (
			event: { messages: never[] },
			ctx: never,
		) => Promise<{ messages: unknown[] }>;
		const raw = [
			...Array.from({ length: 12 }, (_, i) =>
				i % 2
					? assistantMessage("history ".repeat(6000), i + 1)
					: userMessage("history ".repeat(6000), i + 1),
			),
			...Array.from({ length: 5 }, (_, i) => userMessage("protected", i + 13)),
		];
		const pass = (tokens: number) => {
			const messages = structuredClone(raw);
			return handler({ messages: messages as never[] }, {
				...fakeContext(
					sessionId,
					process.cwd(),
					messages.map((_, i) => `entry-${i + 1}`),
					messages,
				),
				getContextUsage: () => ({
					tokens,
					percent: tokens / 2000,
					contextWindow: 200_000,
				}),
			} as never);
		};
		const startedAt = Date.now();
		db.prepare(
			"UPDATE session_meta SET protected_tail_drain_window_started_at = ?, protected_tail_drain_tokens = 500000 WHERE session_id = ?",
		).run(startedAt, sessionId);
		const first = await pass(156_000);
		await awaitInFlightHistorians(sessionId);
		const bytes = JSON.stringify(first.messages);
		for (let i = 0; i < 2; i++) {
			updateSessionMeta(db, sessionId, { lastResponseTime: Date.now() });
			expect(JSON.stringify((await pass(156_000)).messages)).toBe(bytes);
			await awaitInFlightHistorians(sessionId);
		}
		expect(start).not.toHaveBeenCalled();
		expect(getOrCreateSessionMeta(db, sessionId).compartmentInProgress).toBe(
			false,
		);
		expect(
			log.mock.calls.filter(
				([id, text]) =>
					id === sessionId && String(text).includes("next eligible at"),
			),
		).toHaveLength(1);
		db.prepare(
			"UPDATE session_meta SET protected_tail_drain_window_started_at = ? WHERE session_id = ?",
		).run(Date.now() - DRAIN_WINDOW_MS, sessionId);
		await pass(156_000);
		expect(start).not.toHaveBeenCalled();
		await awaitInFlightHistorians(sessionId);
		expect(start).toHaveBeenCalledTimes(1);
	} finally {
		await awaitInFlightHistorians(sessionId);
		start.mockRestore();
		log.mockRestore();
		clearContextHandlerSession(sessionId);
		closeQuietly(db);
	}
});

describe("Pi context project identity cache", () => {
	it("serves byte-identical output with cached identity and one host-usage read per context", async () => {
		const db = createTestDb();
		const sessionId = "ses-pi-project-identity-cache";
		const project = createTestTempDirFromPath(join(tmpdir(), "mc-pi-project-"));
		const fake = createFakePi();
		let probes = 0;
		let usageReads = 0;
		__setProjectIdentityTestHooks({
			onFilesystemProbe: () => {
				probes += 1;
			},
		});
		try {
			registerPiContextHandler(fake.pi as never, { db });
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: unknown[] } | undefined>;
			const pass = async (): Promise<string> => {
				const messages = [userMessage("stable project request", 1)];
				const result = await handler({ messages: messages as never[] }, {
					...fakeContext(sessionId, project, ["entry-user"], messages as never),
					getContextUsage: () => {
						usageReads += 1;
						return { tokens: 100, percent: 1, contextWindow: 10_000 };
					},
				} as never);
				return createHash("sha256")
					.update(JSON.stringify(result?.messages ?? messages))
					.digest("hex");
			};

			const firstHash = await pass();
			const binding = () =>
				db
					.prepare(
						"SELECT project_path, updated_at FROM session_projects WHERE session_id = ? AND harness = 'pi'",
					)
					.get(sessionId) as {
					project_path: string;
					updated_at: number;
				} | null;
			const firstBinding = binding();
			expect(firstBinding?.project_path).toMatch(/^dir:[0-9a-f]{12}$/);
			expect(probes).toBeGreaterThan(0);
			probes = 0;
			expect(await pass()).toBe(firstHash);
			expect(binding()).toEqual(firstBinding);
			expect(probes).toBe(0);
			expect(usageReads).toBe(2);
		} finally {
			__resetProjectIdentityForTests();
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
			rmSync(project, { recursive: true, force: true });
		}
	});
});

for (const configured of [true, false]) {
	it(`Pi context pass ${configured ? "applies live user TTL edits without a prompt or model change" : "keeps built-in TTL changes frozen"}`, async () => {
		const db = createTestDb();
		const sessionId = `pi-ttl-${configured}`;
		const fake = createFakePi();
		let ttl = configured ? "1h" : "5m";
		const logger = await import("@magic-context/core/shared/logger");
		const logCalls = spyOn(logger, "sessionLog");
		const decision = () =>
			logCalls.mock.calls
				.filter(
					([id, message]) =>
						id === sessionId &&
						typeof message === "string" &&
						message.startsWith("transform:") &&
						message.includes("decision="),
				)
				.at(-1)?.[1];
		// Whether the pass's effective TTL counts the provider cache as expired.
		const expired = () => {
			const meta = getOrCreateSessionMeta(db, sessionId);
			return computeHardCacheExpired(
				meta.cacheTtl,
				meta.lastResponseTime,
				Date.now(),
			);
		};
		try {
			registerPiContextHandler(fake.pi as never, {
				db,
				protectedTokens: 0,
				protectedTags: 0,
				cacheTtlConfig: ttl,
				cacheTtlConfigured: configured,
				resolveForProject: () => ({
					db,
					protectedTokens: 0,
					protectedTags: 0,
					cacheTtlConfig: ttl,
					cacheTtlConfigured: configured,
				}),
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: unknown[] }>;
			const raw = [
				userMessage("hello", 1),
				assistantMessage("keep this cached reply", 2),
				userMessage("next", 3),
			];
			const pass = () => {
				const messages = structuredClone(raw);
				const ctx = {
					...fakeContext(
						sessionId,
						process.cwd(),
						["u1", "a2", "u3"],
						messages,
					),
					model: { provider: "anthropic", id: "opus" },
				};
				return handler({ messages: messages as never[] }, ctx as never);
			};
			await pass();
			queuePendingOp(db, sessionId, 2, "drop");
			updateSessionMeta(db, sessionId, {
				lastResponseTime: Date.now() - 2 * 60 * 60 * 1000,
			});
			ttl = configured ? "13h" : "10m";
			const served = await pass();
			// An expired cache is not an execute pass: the queued drop waits.
			expect(expired()).toBe(!configured);
			expect(decision()).toContain("decision=defer");
			expect(getPendingOps(db, sessionId)).toHaveLength(1);
			expect(getOrCreateSessionMeta(db, sessionId).cacheTtl).toBe(
				configured ? "13h" : "5m",
			);
			if (configured) {
				updateSessionMeta(db, sessionId, { lastResponseTime: Date.now() });
				ttl = "1m";
				expect((await pass()).messages).toEqual(served.messages);
				expect(getOrCreateSessionMeta(db, sessionId).cacheTtl).toBe("1m");
				expect(getPendingOps(db, sessionId)).toHaveLength(1);
				expect(decision()).toContain("decision=defer");
				expect(expired()).toBe(false);
				updateSessionMeta(db, sessionId, {
					lastResponseTime: Date.now() - 120_000,
				});
				await pass();
				expect(expired()).toBe(true);
				expect(decision()).toContain("decision=defer");
				expect(getPendingOps(db, sessionId)).toHaveLength(1);
			}
		} finally {
			logCalls.mockRestore();
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});
}

describe("Pi project binding retry", () => {
	it("logs an actual binding change once and stays quiet for an unchanged pass", async () => {
		const db = createTestDb();
		const sessionId = "ses-pi-binding-change-log";
		const logger = await import("@magic-context/core/shared/logger");
		const log = spyOn(logger, "sessionLog");
		try {
			recordSessionProjectIdentity(db, sessionId, "git:old");
			contextHandlerInternals.updateSessionProjectTracking(
				sessionId,
				"git:new",
				db,
				"/workspace/new",
			);

			const changeLogs = () =>
				log.mock.calls.filter(([, message]) =>
					String(message).startsWith("project binding changed"),
				);
			expect(changeLogs()).toHaveLength(1);
			expect(changeLogs()[0]).toEqual([
				sessionId,
				"project binding changed harness=pi cwd=/workspace/new old=git:old new=git:new memories=0",
			]);

			contextHandlerInternals.updateSessionProjectTracking(
				sessionId,
				"git:new",
				db,
				"/workspace/new",
			);
			expect(changeLogs()).toHaveLength(1);
		} finally {
			log.mockRestore();
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("notifies once per old folder key without moving memories", async () => {
		const db = createTestDb();
		const sessionId = "ses-pi-binding-left-behind";
		const notify = mock((_message: string) => {});
		const logger = await import("@magic-context/core/shared/logger");
		const log = spyOn(logger, "sessionLog");
		const oldDir = "/workspace/old folder";
		const from = `dir:${createHash("md5").update(oldDir).digest("hex").slice(0, 12)}`;
		const observe = (identity: string, directory: string) =>
			contextHandlerInternals.updateSessionProjectTracking(
				sessionId,
				identity,
				db,
				directory,
				notify,
			);
		try {
			db.prepare(
				"INSERT INTO memories(project_path, category, content, normalized_hash, first_seen_at, created_at, updated_at, last_seen_at) VALUES (?, 'fact', 'keep me', 'hash', 1, 1, 1, 1)",
			).run(from);
			observe(from, oldDir);
			observe("git:new", "/workspace/new");
			observe(from, oldDir);
			observe("git:new", "/workspace/new");

			expect(notify).toHaveBeenCalledTimes(1);
			expect(notify.mock.calls[0]?.[0]).toContain(
				"npx @cortexkit/magic-context@latest doctor merge-identities --from '/workspace/old folder' --to git:new\nIt shows what would move. Add --apply to move them.",
			);
			expect(
				log.mock.calls.find(([, line]) => line.includes("notice="))?.[1],
			).toContain(`notice=${JSON.stringify(notify.mock.calls[0]?.[0])}`);
			expect(db.prepare("SELECT project_path FROM memories").all()).toEqual([
				{ project_path: from },
			]);
		} finally {
			log.mockRestore();
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("points to doctor when it cannot offer a repository merge command", () => {
		const db = createTestDb();
		const sessionId = "ses-pi-binding-doctor-guidance";
		const notify = mock((_message: string) => {});
		try {
			db.prepare(
				"INSERT INTO memories(project_path, category, content, normalized_hash, first_seen_at, created_at, updated_at, last_seen_at) VALUES ('git:old', 'fact', 'keep me', 'hash', 1, 1, 1, 1)",
			).run();
			recordSessionProjectIdentity(db, sessionId, "git:old");
			contextHandlerInternals.updateSessionProjectTracking(
				sessionId,
				"git:new",
				db,
				"/workspace/new",
				notify,
			);
			expect(notify.mock.calls[0]?.[0]).toEndWith(
				"Run `npx @cortexkit/magic-context@latest doctor` to see how these memories can be merged.",
			);
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("rate-limits failed writes and logs one recovery", async () => {
		const db = createTestDb();
		const sessionId = "ses-pi-binding-write-log";
		const logger = await import("@magic-context/core/shared/logger");
		const log = spyOn(logger, "sessionLog");
		const clock = spyOn(Date, "now").mockReturnValue(1_000);
		const schema = (
			db
				.prepare(
					"SELECT sql FROM sqlite_master WHERE name = 'session_projects'",
				)
				.get() as {
				sql: string;
			}
		).sql;
		try {
			db.exec("DROP TABLE session_projects");
			const observe = () =>
				contextHandlerInternals.updateSessionProjectTracking(
					sessionId,
					"git:retry",
					db,
					"/workspace/retry",
				);
			observe();
			const failureLogs = () =>
				log.mock.calls.filter(([, message]) =>
					String(message).startsWith("project binding write failed"),
				);
			expect(failureLogs()).toHaveLength(1);
			expect(failureLogs()[0][1]).toContain(
				"project binding write failed harness=pi cwd=/workspace/retry attempted=git:retry:",
			);
			expect(failureLogs()[0][1]).toContain("no such table: session_projects");

			clock.mockReturnValue(1_000 + 599_999);
			observe();
			expect(failureLogs()).toHaveLength(1);

			clock.mockReturnValue(1_000 + 600_000);
			observe();
			expect(failureLogs()).toHaveLength(2);

			db.exec(schema);
			clock.mockReturnValue(1_000 + 600_001);
			observe();
			const recoveryLogs = log.mock.calls.filter(([, message]) =>
				String(message).startsWith("project binding write recovered"),
			);
			expect(recoveryLogs).toHaveLength(1);
			expect(recoveryLogs[0]).toEqual([
				sessionId,
				"project binding write recovered harness=pi cwd=/workspace/retry identity=git:retry",
			]);
			const changeLogs = log.mock.calls.filter(([, message]) =>
				String(message).startsWith("project binding changed"),
			);
			expect(changeLogs).toHaveLength(1);
			// Recovery is also the first successful binding write, so it reports the
			// actual no-binding → project transition.
			expect(changeLogs[0][1]).toContain("old=none new=git:retry");
			const persisted = db
				.prepare(
					"SELECT project_path FROM session_projects WHERE session_id = ? AND harness = 'pi'",
				)
				.get(sessionId) as { project_path: string };
			expect(persisted.project_path).toBe("git:retry");
		} finally {
			clock.mockRestore();
			log.mockRestore();
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("retries a failed first write without adding steady-state writes", () => {
		const db = createTestDb();
		const sessionId = "ses-pi-retry-binding";
		const schema = (
			db
				.prepare(
					"SELECT sql FROM sqlite_master WHERE name = 'session_projects'",
				)
				.get() as {
				sql: string;
			}
		).sql;
		try {
			db.exec("DROP TABLE session_projects");
			contextHandlerInternals.updateSessionProjectTracking(
				sessionId,
				"git:retry",
				db,
			);
			db.exec(schema);
			contextHandlerInternals.updateSessionProjectTracking(
				sessionId,
				"git:retry",
				db,
			);
			const binding = () =>
				db
					.prepare(
						"SELECT project_path, updated_at FROM session_projects WHERE session_id = ? AND harness = 'pi'",
					)
					.get(sessionId);
			const first = binding();
			expect(first).toMatchObject({ project_path: "git:retry" });
			contextHandlerInternals.updateSessionProjectTracking(
				sessionId,
				"git:retry",
				db,
			);
			expect(binding()).toEqual(first);
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});
});

describe("Pi protected-token floor wiring", () => {
	it("snapshots the derived floor instead of a project-only decrease", async () => {
		const db = createTestDb();
		const sessionId = "ses-pi-project-protected-floor";
		const project = createTestTempDirFromPath(
			join(tmpdir(), "mc-pi-protected-floor-"),
		);
		const fake = createFakePi();
		try {
			registerPiContextHandler(fake.pi as never, {
				db,
				protectedTokens: 4_000,
				protectedTokenTierOverrides: { project: 4_000 },
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: unknown[] } | undefined>;
			const messages = [userMessage("keep the derived protection floor", 1)];
			await handler({ messages: messages as never[] }, {
				...fakeContext(sessionId, project, ["entry-user"], messages),
				getContextUsage: () => ({
					tokens: 1_000,
					percent: 0.5,
					contextWindow: 200_000,
				}),
			} as never);

			expect(readEpochFloorSnapshot(db, sessionId)).toBe(16_000);
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
			rmSync(project, { recursive: true, force: true });
		}
	});
});

describe("Pi pressure guards", () => {
	it("keeps the emergency recovery bump as a floor instead of a cap", () => {
		const src = readFileSync(
			join(import.meta.dir, "context-handler.ts"),
			"utf8",
		);

		expect(src).toContain("usagePercentage = Math.max(usagePercentage, 95)");
		expect(src).not.toContain("usagePercentage = 95;");
	});
	describe("two-pass tool reclaim source invariants", () => {
		it("only advances reclaim on a priced application opportunity", () => {
			// Whitespace-normalized so the formatter's line-wrapping of long boolean
			// chains cannot break a check that is about the predicate, not layout.
			const src = readFileSync(
				join(import.meta.dir, "context-handler.ts"),
				"utf8",
			).replace(/\s+/g, " ");
			expect(src).toContain("let pendingOpsDidMutate = false");
			expect(src).toContain("let heuristicOrReasoningDidMutate = false");
			// The permission is the shared predicate the historian's redundancy
			// skip also uses.
			expect(src).toContain(
				"isCacheBustingPass = reclaimRidePermitted(rideSignals, ridePermissionGate)",
			);
			expect(src).toContain("if (identityRebuild) {");
			expect(src).toMatch(
				/if \(identityRebuild\)[\s\S]*?args\.schedulerDecision = "execute";[\s\S]*?isCacheBustingPass = prefixMutationAllowed;/,
			);
			expect(src).toContain(
				"const toolReclaimApplicationOpportunity = isCacheBustingPass",
			);
			expect(src).toContain(
				"if (toolReclaimApplicationOpportunity && !emergencyDropEligible)",
			);
			expect(src).toContain("if (toolReclaimApplicationOpportunity) {");
			expect(src).toContain("recentSupersessionOwnerMessageIds");
			expect(src).toContain("heuristicsResult.droppedStaleReduceCalls");
			expect(src).toContain("buildSyntheticToolReclaimOps");
			expect(src).not.toContain(
				"const alreadyMutatingThisPass = executedWorkThisPass",
			);
		});
	});
});

describe("Pi reasoning variant cache policy", () => {
	it.each([
		"claude-sonnet-5-5",
		"claude-haiku-5-5",
		"claude-fable-5-2",
		"claude-mythos-5-1",
		"claude-mythos-5-2",
		"claude-opus-5-5",
	])("Pi anthropic/%s effort change leaves queued work deferred", async (id) => {
		const db = createTestDb();
		const sessionId = `ses-pi-effort-${id}`;
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, { db, protectedTags: 0 });
			const contextHandler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			const model = {
				provider: "anthropic",
				id,
				api: "anthropic-messages",
				contextWindow: 100_000,
			};
			const runPass = async () => {
				const messages = [
					userMessage("keep", 1),
					assistantMessage("queued evidence", 2),
				];
				return contextHandler({ messages: messages as never[] }, {
					...fakeContext(
						sessionId,
						process.cwd(),
						["entry-1", "entry-2"],
						messages,
					),
					model,
				} as never);
			};
			await runPass();
			decisionLogs.clearTransformDecisionSession(sessionId);
			const before = JSON.stringify((await runPass()).messages);
			queuePendingOp(db, sessionId, 2, "drop");
			const queued = getPendingOps(db, sessionId);
			expect(queued).toHaveLength(1);

			const selectLevel = fake.handlers.get("thinking_level_select");
			if (!selectLevel) throw new Error("Pi effort handler not registered");
			await selectLevel(
				{ previousLevel: "high", level: "xhigh" } as never,
				{
					...fakeContext(sessionId),
					model,
				} as never,
			);
			expect(
				contextHandlerInternals.variantRefreshStateForTests(sessionId),
			).toEqual({
				history: false,
				systemPrompt: false,
				materialization: false,
			});
			const after = JSON.stringify((await runPass()).messages);
			expect(after).toBe(before);
			expect(decisionLogs.__test.getPendingPi(sessionId)).toBeUndefined();
			expect(getPendingOps(db, sessionId)).toEqual(queued);
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("Pi anthropic/claude-opus-4-1 effort change still schedules a flush", async () => {
		const db = createTestDb();
		const sessionId = "ses-pi-effort-flush-opus-4-1";
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, { db });
			const selectLevel = fake.handlers.get("thinking_level_select");
			if (!selectLevel) throw new Error("Pi effort handler not registered");
			await selectLevel(
				{ previousLevel: "high", level: "xhigh" } as never,
				{
					...fakeContext(sessionId),
					model: { provider: "anthropic", id: "claude-opus-4-1" },
				} as never,
			);
			expect(
				contextHandlerInternals.variantRefreshStateForTests(sessionId),
			).toEqual({
				history: true,
				systemPrompt: true,
				materialization: true,
			});
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it.each([
		["Astra canonical xhigh -> high", "openai", "gpt-6-astra", false],
		["Astra Codex alias xhigh -> high", "openai-codex", "gpt-6-astra", false],
		[
			"Astra Copilot alias xhigh -> high",
			"github-copilot",
			"gpt-6-astra",
			false,
		],
		["Fable 5.1 remains non-busting", "anthropic", "claude-fable-5-1", false],
		[
			"older Anthropic behavior remains busting",
			"anthropic",
			"claude-opus-4-1",
			true,
		],
		[
			"unrelated OpenAI behavior remains non-busting",
			"openai",
			"gpt-5.6-sol",
			false,
		],
	] as const)("%s", (_label, provider, model, expected) => {
		expect(piVariantChangeBustsProviderCache(provider, model)).toBe(expected);
	});

	it("Astra thinking-level event logs deferral and leaves all flush signals clear", async () => {
		const db = createTestDb();
		const sessionId = "ses-pi-astra-variant";
		const fake = createFakePi();
		const logs: string[] = [];
		const restoreLog =
			contextHandlerInternals.setVariantChangeLogObserverForTests((message) =>
				logs.push(message),
			);
		try {
			registerPiContextHandler(fake.pi as never, { db });
			const handler = fake.handlers.get("thinking_level_select") as (
				event: { level: string; previousLevel: string },
				ctx: never,
			) => Promise<void>;
			await handler({ level: "high", previousLevel: "xhigh" }, {
				...fakeContext(sessionId),
				model: { provider: "openai-codex", id: "gpt-6-astra" },
			} as never);

			expect(
				contextHandlerInternals.variantRefreshStateForTests(sessionId),
			).toEqual({
				history: false,
				systemPrompt: false,
				materialization: false,
			});
			expect(logs).toEqual([
				"variant changed (xhigh -> high) on openai-codex/gpt-6-astra without a proven natural cache bust; deferring flush to next natural bust",
			]);
		} finally {
			restoreLog();
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});
});

describe("Pi scheduler decision observability", () => {
	async function runPass(
		handler: (
			event: { messages: never[] },
			ctx: never,
		) => Promise<{ messages: never[] } | undefined>,
		sessionId: string,
		messages: ReturnType<typeof userMessage>[],
		usagePercentage = 0,
	): Promise<void> {
		await handler({ messages: messages as never[] }, {
			...fakeContext(
				sessionId,
				process.cwd(),
				messages.map((_message, index) => `entry-${index}`),
				messages as never,
			),
			getContextUsage: () => ({
				tokens: usagePercentage * 1_000,
				percent: usagePercentage,
				contextWindow: 100_000,
			}),
		} as never);
	}

	it("applies pending automatic reclaim on the first busting pass of a marathon turn", async () => {
		const db = createTestDb();
		const sessionId = "ses-first-busting-pass-reclaim";
		const lines: string[] = [];
		const restoreObserver =
			contextHandlerInternals.setPendingDecisionLogObserverForTests((line) =>
				lines.push(line),
			);
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				heuristics: {},
				injection: { injectionBudgetTokens: 10_000 },
				protectedTags: 1,
			});
			const handler = fake.handlers.get("context") as Parameters<
				typeof runPass
			>[0];
			const coveredUser = userMessage("covered request", 1);
			const coveredAssistant = assistantMessage("covered answer", 2);
			const firstPass = [coveredUser, coveredAssistant];
			await runPass(handler, sessionId, firstPass);

			const reclaimTag = getTagsBySession(db, sessionId).find(
				(tag) => tag.status === "active",
			);
			expect(reclaimTag).toBeDefined();
			queuePendingOp(db, sessionId, reclaimTag?.id ?? -1, "drop");
			appendCompartments(db, sessionId, [
				{
					sequence: 0,
					startMessage: 1,
					endMessage: 2,
					startMessageId: "entry-0",
					endMessageId: "entry-1",
					title: "Published history",
					content: "U: covered request\nA: covered answer",
					p1: "U: covered request\nA: covered answer",
				},
			]);
			signalPiDeferredHistoryRefresh(sessionId);
			signalPiDeferredMaterialization(sessionId);
			lines.length = 0;

			const marathonPass = [
				coveredUser,
				coveredAssistant,
				userMessage("keep steering", 3),
				assistantToolCall("call-1", "ctx_reduce", {}, 4),
			];
			await runPass(handler, sessionId, marathonPass, 75);

			expect(lines).toContain(
				"pending ops WILL APPLY — reason=deferred_publication, pendingOps=1 context=75.0%",
			);
			// The fall-through label names the reclaim ride that granted the pass.
			// It used to read "scheduler_execute", which is not the permission.
			expect(lines).toContain(
				"heuristics WILL RUN — reason=ride=publishedHistory (pendingOps=1, scheduler=execute), context=75.0%, turn=n/a",
			);
			expect(getPendingOps(db, sessionId)).toHaveLength(0);
			expect(
				getTagsBySession(db, sessionId).find((tag) => tag.id === reclaimTag?.id)
					?.status,
			).toBe("dropped");
			expect(consumeDeferredHistoryRefresh(sessionId)).toBe(false);
			expect(consumeDeferredMaterialization(sessionId)).toBe(false);
		} finally {
			restoreObserver();
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("Pi pipeline holds a queued protected tool through priced passes and releases after rotation", async () => {
		const db = createTestDb();
		const sessionId = "ses-pi-held-rotation";
		const fake = createFakePi();
		registerPiContextHandler(fake.pi as never, {
			db,
			protectedTools: { custom: 2 },
			protectedTokens: 4000,
			protectedTags: 0,
			heuristics: {},
			injection: { injectionBudgetTokens: 10000 },
		});
		const handler = fake.handlers.get("context") as Parameters<
			typeof runPass
		>[0];
		const messages = [userMessage("start", 1)];
		for (let n = 1; n <= 3; n++) {
			messages.push(assistantToolCall(`custom-${n}`, "custom", {}, n * 2), {
				...toolResultMessage(`custom-${n}`, `custom result ${n}`, n * 2 + 1),
				toolName: "custom",
			});
		}
		for (let n = 1; n <= 3; n++) {
			const output = Array.from(
				{ length: 3000 },
				(_, i) => `${i * 7919 + n * 104729}:${i * 3571}!`,
			).join(" ");
			messages.push(assistantToolCall(`bash-${n}`, "bash", {}, 10 + n * 2), {
				...toolResultMessage(`bash-${n}`, output, 11 + n * 2),
				toolName: "bash",
			});
		}
		for (let n = 20; n < 40; n++)
			messages.push(userMessage(`later work ${n}`, n));
		try {
			await runPass(handler, sessionId, structuredClone(messages));
			const tag = getTagsBySession(db, sessionId).find(
				(tag) => tag.messageId === "custom-2" && tag.type === "tool",
			);
			expect(tag).toBeDefined();
			if (!tag) throw new Error("The protected tool result was not tagged");
			const ack = await createCtxReduceTool({
				db,
				protectedTools: { custom: 2 },
				floor: 4000,
			}).execute(
				"held-tool",
				{ drop: String(tag.tagNumber) },
				new AbortController().signal,
				undefined,
				fakeContext(sessionId) as never,
			);
			expect((ack.content[0] as { text: string }).text).toBe("1 tag stamped.");
			const status = () =>
				getTagsBySession(db, sessionId).find(
					(row) => row.tagNumber === tag.tagNumber,
				)?.status;
			for (let n = 0; n < 2; n++) {
				signalPiPendingMaterialization(sessionId);
				await runPass(handler, sessionId, structuredClone(messages));
				expect(status()).toBe("active");
			}
			expect(
				getPendingOps(db, sessionId).some((op) => op.tagId === tag.tagNumber),
			).toBe(true);
			messages.push(assistantToolCall("custom-4", "custom", {}, 50), {
				...toolResultMessage("custom-4", "new custom result", 51),
				toolName: "custom",
			});
			await runPass(handler, sessionId, structuredClone(messages));
			expect(status()).toBe("active");
			signalPiPendingMaterialization(sessionId);
			await runPass(handler, sessionId, structuredClone(messages));
			expect(status()).toBe("dropped");
			expect(
				getPendingOps(db, sessionId).some((op) => op.tagId === tag.tagNumber),
			).toBe(false);
			await runPass(handler, sessionId, structuredClone(messages));
			expect(status()).toBe("dropped");
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("keeps scheduler_defer for a genuine below-threshold refusal", async () => {
		const db = createTestDb();
		const sessionId = "ses-decision-log-genuine-defer";
		const lines: string[] = [];
		const restoreObserver =
			contextHandlerInternals.setPendingDecisionLogObserverForTests((line) =>
				lines.push(line),
			);
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				heuristics: {},
			});
			const handler = fake.handlers.get("context") as Parameters<
				typeof runPass
			>[0];
			const firstPass = [
				userMessage("first", 1),
				assistantMessage("answer", 2),
			];
			await runPass(handler, sessionId, firstPass);
			lines.length = 0;
			queuePendingOp(db, sessionId, 1, "drop");
			updateSessionMeta(db, sessionId, {
				lastContextPercentage: 20,
				lastInputTokens: 20_000,
				lastResponseTime: Date.now(),
			});
			const freshTurn = [
				userMessage("second", 3),
				assistantMessage("answer", 4),
			];
			await runPass(handler, sessionId, freshTurn);

			expect(lines).toContain(
				"pending ops WILL NOT APPLY — reason=scheduler_defer pendingOps=1 context=20.0%",
			);
			expect(lines).toContain(
				"heuristics WILL NOT RUN — reason=scheduler_defer",
			);
		} finally {
			restoreObserver();
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("applies queued reclaim once at reclaim_threshold_percentage with hysteresis and re-arms below threshold - delta", async () => {
		const db = createTestDb();
		const sessionId = "ses-reclaim-threshold-hysteresis";
		const lines: string[] = [];
		const restoreObserver =
			contextHandlerInternals.setPendingDecisionLogObserverForTests((line) =>
				lines.push(line),
			);
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				heuristics: {},
				scheduler: {
					executeThresholdPercentage: 85,
					reclaimThresholdPercentage: 60,
				},
			});
			const handler = fake.handlers.get("context") as Parameters<
				typeof runPass
			>[0];
			const firstPass = [
				userMessage("first", 1),
				assistantMessage("answer", 2),
			];
			await runPass(handler, sessionId, firstPass);

			// Below reclaimThresholdPercentage (50% < 60%): stays scheduler_defer.
			lines.length = 0;
			queuePendingOp(db, sessionId, 1, "drop");
			updateSessionMeta(db, sessionId, {
				lastContextPercentage: 50,
				lastInputTokens: 50_000,
				lastResponseTime: Date.now(),
			});
			await runPass(handler, sessionId, [
				userMessage("second", 3),
				assistantMessage("answer", 4),
			]);
			expect(lines).toContain(
				"pending ops WILL NOT APPLY — reason=scheduler_defer pendingOps=1 context=50.0%",
			);
			expect(lines).toContain(
				"heuristics WILL NOT RUN — reason=scheduler_defer",
			);

			// Crosses reclaimThresholdPercentage upward (61% >= 60%, < 85%): applies once.
			lines.length = 0;
			updateSessionMeta(db, sessionId, {
				lastContextPercentage: 61,
				lastInputTokens: 61_000,
				lastResponseTime: Date.now(),
			});
			await runPass(handler, sessionId, [
				userMessage("third", 5),
				assistantMessage("answer", 6),
			]);
			expect(lines).toContain(
				"pending ops WILL APPLY — reason=reclaim_threshold, pendingOps=1 context=61.0%",
			);
			expect(lines).toContain(
				"heuristics WILL RUN — reason=reclaim_threshold, context=61.0%, turn=n/a",
			);

			// Still above threshold - delta (62% >= 55%): disarmed by hysteresis, stays scheduler_defer.
			lines.length = 0;
			queuePendingOp(db, sessionId, 3, "drop");
			updateSessionMeta(db, sessionId, {
				lastContextPercentage: 62,
				lastInputTokens: 62_000,
				lastResponseTime: Date.now(),
			});
			await runPass(handler, sessionId, [
				userMessage("fourth", 7),
				assistantMessage("answer", 8),
			]);
			expect(lines).toContain(
				"pending ops WILL NOT APPLY — reason=scheduler_defer pendingOps=2 context=62.0%",
			);
			expect(lines).toContain(
				"heuristics WILL NOT RUN — reason=scheduler_defer",
			);

			// Drops below threshold - delta (50% < 55%): re-arms without firing.
			lines.length = 0;
			updateSessionMeta(db, sessionId, {
				lastContextPercentage: 50,
				lastInputTokens: 50_000,
				lastResponseTime: Date.now(),
			});
			await runPass(handler, sessionId, [
				userMessage("fifth", 9),
				assistantMessage("answer", 10),
			]);
			expect(lines).toContain(
				"pending ops WILL NOT APPLY — reason=scheduler_defer pendingOps=2 context=50.0%",
			);

			// Crosses upward again (61% >= 60%): fires again.
			lines.length = 0;
			updateSessionMeta(db, sessionId, {
				lastContextPercentage: 61,
				lastInputTokens: 61_000,
				lastResponseTime: Date.now(),
			});
			await runPass(handler, sessionId, [
				userMessage("sixth", 11),
				assistantMessage("answer", 12),
			]);
			expect(lines).toContain(
				"pending ops WILL APPLY — reason=reclaim_threshold, pendingOps=2 context=61.0%",
			);
		} finally {
			restoreObserver();
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("disables middle-mark reclaim when reclaim_threshold_percentage is 0", async () => {
		const db = createTestDb();
		const sessionId = "ses-reclaim-threshold-disabled";
		const lines: string[] = [];
		const restoreObserver =
			contextHandlerInternals.setPendingDecisionLogObserverForTests((line) =>
				lines.push(line),
			);
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				heuristics: {},
				scheduler: {
					executeThresholdPercentage: 85,
					reclaimThresholdPercentage: 0,
				},
			});
			const handler = fake.handlers.get("context") as Parameters<
				typeof runPass
			>[0];
			await runPass(handler, sessionId, [
				userMessage("first", 1),
				assistantMessage("answer", 2),
			]);
			lines.length = 0;
			queuePendingOp(db, sessionId, 1, "drop");
			updateSessionMeta(db, sessionId, {
				lastContextPercentage: 65,
				lastInputTokens: 65_000,
				lastResponseTime: Date.now(),
			});
			await runPass(handler, sessionId, [
				userMessage("second", 3),
				assistantMessage("answer", 4),
			]);
			expect(lines).toContain(
				"pending ops WILL NOT APPLY — reason=scheduler_defer pendingOps=1 context=65.0%",
			);
		} finally {
			restoreObserver();
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("drops explicitFlush from the label when only published history granted the pass", async () => {
		const db = createTestDb();
		const sessionId = "ses-decision-log-published-history-ride";
		const lines: string[] = [];
		const restoreObserver =
			contextHandlerInternals.setPendingDecisionLogObserverForTests((line) =>
				lines.push(line),
			);
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				heuristics: {},
				injection: { injectionBudgetTokens: 10_000 },
				protectedTags: 1,
			});
			const handler = fake.handlers.get("context") as Parameters<
				typeof runPass
			>[0];
			const coveredUser = userMessage("covered request", 1);
			const coveredAssistant = assistantMessage("covered answer", 2);
			await runPass(handler, sessionId, [coveredUser, coveredAssistant]);

			const reclaimTag = getTagsBySession(db, sessionId).find(
				(tag) => tag.status === "active",
			);
			queuePendingOp(db, sessionId, reclaimTag?.id ?? -1, "drop");
			appendCompartments(db, sessionId, [
				{
					sequence: 0,
					startMessage: 1,
					endMessage: 2,
					startMessageId: "entry-0",
					endMessageId: "entry-1",
					title: "Published history",
					content: "U: covered request\nA: covered answer",
					p1: "U: covered request\nA: covered answer",
				},
			]);
			// Same scenario as the marathon drain above minus the deferred
			// materialization signal, so explicitFlush is false and published
			// history is the only ride. A label that ignored the ride signals
			// would print the same reason for both passes.
			signalPiDeferredHistoryRefresh(sessionId);
			lines.length = 0;

			await runPass(
				handler,
				sessionId,
				[
					coveredUser,
					coveredAssistant,
					userMessage("keep steering", 3),
					assistantToolCall("call-1", "ctx_reduce", {}, 4),
				],
				75,
			);

			expect(lines).toContain(
				"pending ops WILL APPLY — reason=ride=publishedHistory (scheduler=execute), pendingOps=1 context=75.0%",
			);
			expect(lines).toContain(
				"heuristics WILL RUN — reason=ride=publishedHistory (pendingOps=1, scheduler=execute), context=75.0%, turn=n/a",
			);
		} finally {
			restoreObserver();
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});
});

describe("Pi hard cache expiry", () => {
	const { isPiHardCacheExpired } = contextHandlerInternals;

	it("defers rather than hard-folds at the exact TTL boundary", () => {
		const lastResponseTime = 1_700_000_000_000;
		const ttlMs = 5 * 60 * 1_000;

		expect(
			isPiHardCacheExpired(lastResponseTime, ttlMs, lastResponseTime + ttlMs),
		).toBe(false);
		expect(
			isPiHardCacheExpired(
				lastResponseTime,
				ttlMs,
				lastResponseTime + ttlMs + 1,
			),
		).toBe(true);
	});
});

describe("stable tag identity reuse window", () => {
	it("contains only real ids from the latest successful pass", () => {
		const sessionId = "ses-reuse-window";
		try {
			contextHandlerInternals.recordSuccessfulTaggedMessageIds(sessionId, [
				"entry-a",
				"entry-b",
				undefined,
				"pi-msg-2-10-user",
			]);
			contextHandlerInternals.recordSuccessfulTaggedMessageIds(sessionId, [
				"entry-b",
				"entry-c",
			]);

			expect(
				Array.from(
					contextHandlerInternals.getTaggedStableMessageIdsForTests(sessionId),
				).sort(),
			).toEqual(["entry-b", "entry-c"]);
		} finally {
			clearContextHandlerSession(sessionId);
		}
	});
});

describe("persisted Pi text identity vectors", () => {
	const twoTextMessage = (first: string, second?: string) =>
		assistantMessage("unused", 2, {
			content: [first, second]
				.filter((text): text is string => text !== undefined)
				.map((text) => ({ type: "text", text })),
		});

	it("does not rebind the deleted leading sibling's tag to the survivor", () => {
		const db = createTestDb();
		const sessionId = "ses-text-sibling-drift";
		try {
			const tagger = createTagger();
			tagger.initFromDb(sessionId, db);
			const seedMessages = [twoTextMessage("A", "B")];
			const seed = createPiTranscript(seedMessages, sessionId, ["entry-m"]);
			tagTranscript(sessionId, seed, tagger, db);
			seed.commit();
			expect(textOf(seedMessages[0])).toBe("§1§ A§2§ B");

			const survivorMessages = [twoTextMessage("B")];
			const survivor = createPiTranscript(survivorMessages, sessionId, [
				"entry-m",
			]);
			const plan = contextHandlerInternals.buildPiTextIdentityPlan(
				db,
				sessionId,
				tagger,
				survivor,
				new Set(["entry-m"]),
			);
			expect(plan.driftedMessageIds.has("entry-m")).toBe(true);
			expect(plan.reusableMessageIds.has("entry-m")).toBe(false);

			tagTranscript(sessionId, survivor, tagger, db, {
				reuseMessageIds: plan.reusableMessageIds,
				textIdentityDriftMessageIds: plan.driftedMessageIds,
				textIdentitySourceCache: plan.sourceCache,
			});
			survivor.commit();
			const survivorContent = (
				survivorMessages[0] as {
					content: Array<{ type: string; text?: string }>;
				}
			).content;
			expect(survivorContent[0]?.text).toBe("§3§ B");
			expect(survivorContent[0]?.text?.startsWith("§1§")).toBe(false);
			const rows = db
				.prepare(
					"SELECT tag_number AS tagNumber, message_id AS messageId FROM tags WHERE session_id = ? ORDER BY tag_number",
				)
				.all(sessionId) as Array<{ tagNumber: number; messageId: string }>;
			expect(rows).toHaveLength(3);
			expect(rows[2]?.messageId).toContain(":mc-text-v1:");
		} finally {
			closeQuietly(db);
			clearContextHandlerSession(sessionId);
		}
	});

	it("keeps unchanged messages byte-identical without database writes", () => {
		const db = createTestDb();
		const sessionId = "ses-text-vector-unchanged";
		try {
			const tagger = createTagger();
			tagger.initFromDb(sessionId, db);
			const seedMessages = [twoTextMessage("A", "B")];
			const seed = createPiTranscript(seedMessages, sessionId, ["entry-m"]);
			tagTranscript(sessionId, seed, tagger, db);
			seed.commit();
			const expectedBytes = JSON.stringify(seed.getOutputMessages());

			const replayMessages = [twoTextMessage("A", "B")];
			const replay = createPiTranscript(replayMessages, sessionId, ["entry-m"]);
			const plan = contextHandlerInternals.buildPiTextIdentityPlan(
				db,
				sessionId,
				tagger,
				replay,
				new Set(["entry-m"]),
			);
			expect(plan.driftedMessageIds.size).toBe(0);
			expect(plan.reusableMessageIds.has("entry-m")).toBe(true);
			const beforeChanges = (
				db.prepare("SELECT total_changes() AS count").get() as { count: number }
			).count;

			tagTranscript(sessionId, replay, tagger, db, {
				reuseMessageIds: plan.reusableMessageIds,
				textIdentityDriftMessageIds: plan.driftedMessageIds,
				textIdentitySourceCache: plan.sourceCache,
			});
			replay.commit();
			const afterChanges = (
				db.prepare("SELECT total_changes() AS count").get() as { count: number }
			).count;

			expect(JSON.stringify(replay.getOutputMessages())).toBe(expectedBytes);
			expect(afterChanges).toBe(beforeChanges);
		} finally {
			closeQuietly(db);
			clearContextHandlerSession(sessionId);
		}
	});
});

describe("Pi fallback tag adoption", () => {
	type RawTagRow = {
		tagNumber: number;
		messageId: string;
		status: string;
		byteSize: number | null;
		reasoningByteSize: number | null;
		inputByteSize: number | null;
		tokenCount: number | null;
		inputTokenCount: number | null;
		reasoningTokenCount: number | null;
		toolOwnerMessageId: string | null;
	};

	function readTagRow(
		db: ReturnType<typeof createTestDb>,
		sessionId: string,
		tagNumber: number,
	): RawTagRow | undefined {
		const row = db
			.prepare(
				`SELECT tag_number AS tagNumber,
				        message_id AS messageId,
				        status,
				        byte_size AS byteSize,
				        reasoning_byte_size AS reasoningByteSize,
				        input_byte_size AS inputByteSize,
				        token_count AS tokenCount,
				        input_token_count AS inputTokenCount,
				        reasoning_token_count AS reasoningTokenCount,
				        tool_owner_message_id AS toolOwnerMessageId
				 FROM tags
				 WHERE session_id = ? AND tag_number = ?`,
			)
			.get(sessionId, tagNumber) as RawTagRow | null | undefined;
		return row ?? undefined;
	}

	function sourceContent(
		db: ReturnType<typeof createTestDb>,
		sessionId: string,
		tagNumber: number,
	): string | undefined {
		const row = db
			.prepare(
				"SELECT content FROM source_contents WHERE session_id = ? AND tag_id = ?",
			)
			.get(sessionId, tagNumber) as { content: string } | null | undefined;
		return row?.content;
	}

	function saveSource(
		db: ReturnType<typeof createTestDb>,
		sessionId: string,
		tagNumber: number,
		content: string,
	): void {
		db.prepare(
			"INSERT INTO source_contents (session_id, tag_id, content, created_at, harness) VALUES (?, ?, ?, ?, 'pi')",
		).run(sessionId, tagNumber, content, Date.now());
	}

	it("unbinds the pi-msg fallback alias while preserving the adopted §N§ prefix", () => {
		const db = createTestDb();
		try {
			const sessionId = "ses-pi-fallback-adoption";
			const tagger = createTagger();
			tagger.initFromDb(sessionId, db);

			const fallbackMessages = [userMessage("hello", 10)];
			const fallbackTranscript = createPiTranscript(
				fallbackMessages,
				sessionId,
				[undefined],
			);
			const fallbackId = fallbackTranscript.messages[0]?.info.id;
			expect(fallbackId).toBe("pi-msg-0-10-user");
			if (!fallbackId) throw new Error("missing fallback id");
			const fallbackFingerprints =
				contextHandlerInternals.buildEntryFingerprintMap(
					fallbackMessages,
					() => fallbackId,
				);

			tagTranscript(sessionId, fallbackTranscript, tagger, db, {
				entryFingerprintByMessageId: fallbackFingerprints,
			});
			fallbackTranscript.commit();
			expect(textOf(fallbackMessages[0])).toBe("§1§ hello");
			expect(tagger.getTag(sessionId, `${fallbackId}:p0`, "message")).toBe(1);

			// Next pass starts with a data_version-only cache hit after the tagger's
			// own write, then Pi migrates the fallback row to the real entry id.
			tagger.initFromDb(sessionId, db);
			const realId = "entry-real-user";
			const realMessages = [userMessage("hello", 10)];
			const realFingerprints = contextHandlerInternals.buildEntryFingerprintMap(
				realMessages,
				() => realId,
			);
			contextHandlerInternals.adoptPiFallbackTags(
				db,
				sessionId,
				tagger,
				realFingerprints,
			);
			expect(
				tagger.getTag(sessionId, `${fallbackId}:p0`, "message"),
			).toBeUndefined();
			expect(tagger.getTag(sessionId, `${realId}:p0`, "message")).toBe(1);

			const realTranscript = createPiTranscript(realMessages, sessionId, [
				realId,
			]);
			tagTranscript(sessionId, realTranscript, tagger, db, {
				entryFingerprintByMessageId: realFingerprints,
			});
			realTranscript.commit();
			expect(textOf(realMessages[0])).toBe("§1§ hello");

			// A later data_version-only cache hit must not resurrect the old alias.
			tagger.initFromDb(sessionId, db);
			expect(
				tagger.assignTag(sessionId, `${fallbackId}:p0`, "message", 5, db),
			).toBe(2);
		} finally {
			closeQuietly(db);
		}
	});

	it("re-probes a stale negative after fingerprint construction before skipping adoption", () => {
		const dir = createTestTempDirFromPath(
			join(tmpdir(), "mc-pi-fallback-race-"),
		);
		const dbPath = join(dir, "context.db");
		const db = createTestDb(dbPath);
		const siblingDb = createTestDb(dbPath);
		try {
			db.exec("PRAGMA journal_mode = WAL");
			siblingDb.exec("PRAGMA journal_mode = WAL");
			const sessionId = "ses-pi-fallback-negative-race";
			const realId = "entry-real-raced";
			const fallbackId = "pi-msg-0-10-user";
			const messages = [userMessage("raced message", 10)];
			const fingerprints = contextHandlerInternals.buildEntryFingerprintMap(
				messages,
				() => realId,
			);
			const fingerprint = fingerprints.get(realId);
			if (!fingerprint) throw new Error("missing test fingerprint");
			const tagger = createTagger();
			tagger.initFromDb(sessionId, db);

			// This commit lands after the caller's negative preflight and fingerprint
			// construction, matching a sibling Pi process on the same session.
			insertTag(
				siblingDb,
				sessionId,
				`${fallbackId}:p0`,
				"message",
				13,
				7,
				0,
				null,
				0,
				null,
				fingerprint,
				{ tokenCount: 3, inputTokenCount: 0, reasoningTokenCount: 0 },
			);

			contextHandlerInternals.adoptPiFallbackTags(
				db,
				sessionId,
				tagger,
				fingerprints,
				{
					hasFallbackMessageTags: false,
				},
			);
			expect(readTagRow(db, sessionId, 7)?.messageId).toBe(`${realId}:p0`);
			expect(tagger.getTag(sessionId, `${realId}:p0`, "message")).toBe(7);

			const transcript = createPiTranscript(messages, sessionId, [realId]);
			tagTranscript(sessionId, transcript, tagger, db, {
				entryFingerprintByMessageId: fingerprints,
			});
			transcript.commit();
			expect(getTagsBySession(db, sessionId)).toHaveLength(1);
			expect(textOf(messages[0])).toBe("§7§ raced message");
		} finally {
			closeQuietly(siblingDb);
			closeQuietly(db);
			rmSync(dir, { recursive: true, force: true });
		}
	});

	it("migrates dropped sentinelized tool-only owners without allocating a fresh tag", () => {
		const db = createTestDb();
		try {
			const sessionId = "ses-pi-tool-owner-dropped";
			const tagger = createTagger();
			tagger.initFromDb(sessionId, db);

			const fallbackMessages = [
				assistantToolCall("call-dropped", "Read", { path: "/tmp/full" }, 10),
				toolResultMessage("call-dropped", "FULL TOOL OUTPUT", 11),
			];
			const fallbackTranscript = createPiTranscript(
				fallbackMessages,
				sessionId,
				[undefined, undefined],
			);
			tagTranscript(sessionId, fallbackTranscript, tagger, db);
			fallbackTranscript.commit();
			const original = getTagsBySession(db, sessionId).find(
				(tag) => tag.type === "tool",
			);
			expect(original?.tagNumber).toBe(1);
			expect(original?.toolOwnerMessageId).toBe("pi-msg-0-10-assistant");
			db.prepare(
				"UPDATE tags SET status = 'dropped' WHERE session_id = ? AND tag_number = ?",
			).run(sessionId, 1);

			const realOwner = "entry-tool-owner";
			const realMessages = [
				assistantToolCall(
					"call-dropped",
					"Read",
					{ __magic_context_dropped__: true },
					10,
				),
				toolResultMessage("call-dropped", "[dropped §1§]", 11),
			];
			contextHandlerInternals.adoptPiFallbackTags(
				db,
				sessionId,
				tagger,
				new Map(),
				{
					messages: realMessages,
					resolveStableId: (_msg: unknown, index: number) =>
						index === 0 ? realOwner : "entry-tool-result",
					hasFallbackToolOwnerTags: false,
				},
			);

			expect(
				tagger.getToolTag(sessionId, "call-dropped", "pi-msg-0-10-assistant"),
			).toBeUndefined();
			expect(tagger.getToolTag(sessionId, "call-dropped", realOwner)).toBe(1);
			expect(readTagRow(db, sessionId, 1)).toMatchObject({
				status: "dropped",
				toolOwnerMessageId: realOwner,
			});

			const realTranscript = createPiTranscript(realMessages, sessionId, [
				realOwner,
				"entry-tool-result",
			]);
			tagTranscript(sessionId, realTranscript, tagger, db);
			expect(
				getTagsBySession(db, sessionId).filter((tag) => tag.type === "tool"),
			).toHaveLength(1);
			expect(readTagRow(db, sessionId, 1)?.status).toBe("dropped");
		} finally {
			closeQuietly(db);
		}
	});

	it("folds tool-owner collisions into the real-id survivor with max accounting and alias rebinding", () => {
		const db = createTestDb();
		try {
			const sessionId = "ses-pi-tool-owner-fold-max";
			const tagger = createTagger();
			const callId = "call-max";
			const piOwner = "pi-msg-0-10-assistant";
			const realOwner = "entry-tool-owner";
			insertTag(
				db,
				sessionId,
				callId,
				"tool",
				12,
				10,
				1,
				"Read",
				3,
				piOwner,
				null,
				{
					tokenCount: 2,
					inputTokenCount: 1,
					reasoningTokenCount: 0,
				},
			);
			db.prepare(
				"UPDATE tags SET status = 'dropped' WHERE session_id = ? AND tag_number = 10",
			).run(sessionId);
			insertTag(
				db,
				sessionId,
				callId,
				"tool",
				1000,
				20,
				7,
				"Read",
				200,
				realOwner,
				null,
				{
					tokenCount: 300,
					inputTokenCount: 40,
					reasoningTokenCount: 5,
				},
			);
			saveSource(db, sessionId, 20, "duplicate source");
			updateTagStatus(db, sessionId, 20, "dropped");
			capturePiServedArray(
				sessionId,
				[toolResultMessage(callId, "[dropped §20§]")],
				{
					servedTagNumbers: [20],
				},
			);
			tagger.bindToolTag(sessionId, callId, piOwner, 10);
			tagger.bindToolTag(sessionId, callId, realOwner, 20);

			contextHandlerInternals.adoptPiFallbackTags(
				db,
				sessionId,
				tagger,
				new Map(),
				{
					messages: [
						assistantToolCall(
							callId,
							"Read",
							{ __magic_context_dropped__: true },
							10,
						),
					],
					resolveStableId: () => realOwner,
				},
			);

			expect(readTagRow(db, sessionId, 10)).toBeUndefined();
			expect(sourceContent(db, sessionId, 20)).toBe("duplicate source");
			expect(readTagRow(db, sessionId, 20)).toMatchObject({
				status: "dropped",
				byteSize: 1000,
				reasoningByteSize: 7,
				inputByteSize: 200,
				tokenCount: 300,
				inputTokenCount: 40,
				reasoningTokenCount: 5,
				toolOwnerMessageId: realOwner,
			});
			expect(tagger.getToolTag(sessionId, callId, piOwner)).toBeUndefined();
			expect(tagger.getToolTag(sessionId, callId, realOwner)).toBe(20);
			expect(tagger.getToolTagAccounting(sessionId, callId, realOwner)).toEqual(
				{
					byteSize: 1000,
					tokenCount: 300,
					inputByteSize: 200,
					inputTokenCount: 40,
				},
			);
		} finally {
			closeQuietly(db);
		}
	});

	it("retargets pending ops on collision without treating queued drops as applied", () => {
		const db = createTestDb();
		try {
			const sessionId = "ses-pi-tool-owner-pending-fold";
			const tagger = createTagger();
			const callId = "call-pending";
			const piOwner = "pi-msg-0-20-assistant";
			const realOwner = "entry-tool-pending";
			insertTag(db, sessionId, callId, "tool", 10, 30, 0, "Read", 0, piOwner);
			insertTag(db, sessionId, callId, "tool", 20, 31, 0, "Read", 0, realOwner);
			queuePendingOp(db, sessionId, 30, "drop", 100);
			queuePendingOp(db, sessionId, 31, "drop", 101);
			capturePiServedArray(
				sessionId,
				[toolResultMessage(callId, "§31§ result")],
				{
					servedTagNumbers: [31],
				},
			);
			tagger.bindToolTag(sessionId, callId, piOwner, 30);
			tagger.bindToolTag(sessionId, callId, realOwner, 31);

			contextHandlerInternals.adoptPiFallbackTags(
				db,
				sessionId,
				tagger,
				new Map(),
				{
					messages: [assistantToolCall(callId, "Read", {}, 20)],
					resolveStableId: () => realOwner,
				},
			);

			expect(readTagRow(db, sessionId, 30)).toBeUndefined();
			expect(readTagRow(db, sessionId, 31)).toMatchObject({
				status: "active",
				toolOwnerMessageId: realOwner,
			});
			expect(getPendingOps(db, sessionId).map((op) => op.tagId)).toEqual([31]);
		} finally {
			closeQuietly(db);
		}
	});

	it("skips same-timestamp reused-callID ambiguity instead of wrong-migrating", () => {
		const db = createTestDb();
		try {
			const sessionId = "ses-pi-tool-owner-ambiguous";
			const tagger = createTagger();
			const callId = "call-reused";
			const piOwner = "pi-msg-0-30-assistant";
			insertTag(db, sessionId, callId, "tool", 10, 40, 0, "Read", 0, piOwner);
			tagger.bindToolTag(sessionId, callId, piOwner, 40);

			contextHandlerInternals.adoptPiFallbackTags(
				db,
				sessionId,
				tagger,
				new Map(),
				{
					messages: [
						assistantToolCall(callId, "Read", {}, 30),
						assistantToolCall(callId, "Read", {}, 30),
					],
					resolveStableId: (_msg: unknown, index: number) =>
						index === 0 ? "entry-a" : "entry-b",
				},
			);

			expect(readTagRow(db, sessionId, 40)?.toolOwnerMessageId).toBe(piOwner);
			expect(tagger.getToolTag(sessionId, callId, "entry-a")).toBeUndefined();
			expect(tagger.getToolTag(sessionId, callId, "entry-b")).toBeUndefined();
		} finally {
			closeQuietly(db);
		}
	});

	it("keeps side tables attached to the survivor on simple tool-owner rekey", () => {
		const db = createTestDb();
		try {
			const sessionId = "ses-pi-tool-owner-simple-side-tables";
			const tagger = createTagger();
			const callId = "call-side";
			const piOwner = "pi-msg-0-40-assistant";
			const realOwner = "entry-tool-side";
			insertTag(db, sessionId, callId, "tool", 10, 50, 0, "Read", 0, piOwner);
			saveSource(db, sessionId, 50, "original source");
			queuePendingOp(db, sessionId, 50, "drop", 123);
			tagger.bindToolTag(sessionId, callId, piOwner, 50);

			contextHandlerInternals.adoptPiFallbackTags(
				db,
				sessionId,
				tagger,
				new Map(),
				{
					messages: [assistantToolCall(callId, "Read", {}, 40)],
					resolveStableId: () => realOwner,
				},
			);

			expect(readTagRow(db, sessionId, 50)?.toolOwnerMessageId).toBe(realOwner);
			expect(sourceContent(db, sessionId, 50)).toBe("original source");
			expect(getPendingOps(db, sessionId).map((op) => op.tagId)).toEqual([50]);
			expect(tagger.getToolTag(sessionId, callId, realOwner)).toBe(50);
		} finally {
			closeQuietly(db);
		}
	});

	it("remains runnable after the scheme stamp so late-resolving tool owners rekey later", () => {
		const db = createTestDb();
		try {
			const sessionId = "ses-pi-tool-owner-late";
			const tagger = createTagger();
			const callId = "call-late";
			const piOwner = "pi-msg-0-55-assistant";
			const realOwner = "entry-tool-late";
			insertTag(db, sessionId, callId, "tool", 10, 60, 0, "Read", 0, piOwner);
			tagger.bindToolTag(sessionId, callId, piOwner, 60);

			updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });
			expect(getOrCreateSessionMeta(db, sessionId).piStableIdScheme).toBe(1);
			expect(readTagRow(db, sessionId, 60)?.toolOwnerMessageId).toBe(piOwner);

			contextHandlerInternals.adoptPiFallbackTags(
				db,
				sessionId,
				tagger,
				new Map(),
				{
					messages: [assistantToolCall(callId, "Read", {}, 55)],
					resolveStableId: () => realOwner,
				},
			);
			expect(readTagRow(db, sessionId, 60)?.toolOwnerMessageId).toBe(realOwner);

			contextHandlerInternals.adoptPiFallbackTags(
				db,
				sessionId,
				tagger,
				new Map(),
				{
					messages: [assistantToolCall(callId, "Read", {}, 55)],
					resolveStableId: () => realOwner,
				},
			);
			expect(
				getTagsBySession(db, sessionId).filter((tag) => tag.type === "tool"),
			).toHaveLength(1);
		} finally {
			closeQuietly(db);
		}
	});

	it("keeps a racing real-id §N§ stable when later adoption folds the fallback row", () => {
		const db = createTestDb();
		try {
			const sessionId = "ses-pi-message-fold";
			const tagger = createTagger();
			const fallbackId = "pi-msg-0-70-user";
			const realId = "entry-user-real";
			const message = userMessage("hello", 70);
			const fingerprint = contextHandlerInternals
				.buildEntryFingerprintMap([message], () => fallbackId)
				.get(fallbackId);
			if (!fingerprint) throw new Error("missing fingerprint");
			insertTag(
				db,
				sessionId,
				`${fallbackId}:p0`,
				"message",
				10,
				70,
				0,
				null,
				0,
				null,
				fingerprint,
				{ tokenCount: 1, inputTokenCount: null, reasoningTokenCount: null },
			);
			insertTag(
				db,
				sessionId,
				`${realId}:p0`,
				"message",
				100,
				71,
				0,
				null,
				0,
				null,
				null,
				{
					tokenCount: 9,
					inputTokenCount: null,
					reasoningTokenCount: null,
				},
			);
			db.prepare(
				"UPDATE tags SET status = 'dropped' WHERE session_id = ? AND tag_number = 71",
			).run(sessionId);
			saveSource(db, sessionId, 71, "duplicate message source");
			queuePendingOp(db, sessionId, 71, "drop", 200);
			tagger.bindTag(sessionId, `${fallbackId}:p0`, 70);
			tagger.bindTag(sessionId, `${realId}:p0`, 71);
			capturePiServedArray(sessionId, [userMessage("§71§ hello", 70)], {
				servedTagNumbers: [71],
			});

			contextHandlerInternals.adoptPiFallbackTags(
				db,
				sessionId,
				tagger,
				new Map([[realId, fingerprint]]),
			);

			expect(readTagRow(db, sessionId, 70)).toBeUndefined();
			expect(sourceContent(db, sessionId, 71)).toBe("duplicate message source");
			expect(readTagRow(db, sessionId, 71)).toMatchObject({
				messageId: `${realId}:p0`,
				status: "dropped",
				byteSize: 100,
				tokenCount: 9,
			});
			expect(getPendingOps(db, sessionId).map((op) => op.tagId)).toEqual([71]);
			expect(
				tagger.getTag(sessionId, `${fallbackId}:p0`, "message"),
			).toBeUndefined();
			expect(tagger.getTag(sessionId, `${realId}:p0`, "message")).toBe(71);

			const nextPass = [userMessage("hello", 70)];
			const transcript = createPiTranscript(nextPass, sessionId, [realId]);
			tagTranscript(sessionId, transcript, tagger, db, {
				entryFingerprintByMessageId: new Map([[realId, fingerprint]]),
			});
			transcript.commit();
			expect(textOf(nextPass[0])).toBe("§71§ hello");
		} finally {
			closeQuietly(db);
		}
	});

	it("leaves sessions with no pi-msg tool owners unchanged", () => {
		const db = createTestDb();
		try {
			const sessionId = "ses-pi-tool-owner-noop";
			const tagger = createTagger();
			insertTag(
				db,
				sessionId,
				"call-real",
				"tool",
				10,
				80,
				0,
				"Read",
				0,
				"entry-real",
			);
			const before = JSON.stringify(getTagsBySession(db, sessionId));

			contextHandlerInternals.adoptPiFallbackTags(
				db,
				sessionId,
				tagger,
				new Map(),
				{
					messages: [assistantToolCall("call-real", "Read", {}, 80)],
					resolveStableId: () => "entry-real",
				},
			);

			expect(JSON.stringify(getTagsBySession(db, sessionId))).toBe(before);
		} finally {
			closeQuietly(db);
		}
	});

	it("retargets a duplicate-only pending op onto a survivor that lacks it", () => {
		const db = createTestDb();
		try {
			const sessionId = "ses-pi-tool-owner-pending-only-dup";
			const tagger = createTagger();
			const callId = "call-pending-only";
			const piOwner = "pi-msg-0-90-assistant";
			const realOwner = "entry-tool-pending-only";
			// The fallback has no pending op; the real-id row already has one.
			insertTag(db, sessionId, callId, "tool", 10, 90, 0, "Read", 0, piOwner);
			insertTag(db, sessionId, callId, "tool", 20, 91, 0, "Read", 0, realOwner);
			queuePendingOp(db, sessionId, 91, "drop", 110);
			capturePiServedArray(
				sessionId,
				[toolResultMessage(callId, "§91§ result")],
				{
					servedTagNumbers: [91],
				},
			);
			tagger.bindToolTag(sessionId, callId, piOwner, 90);
			tagger.bindToolTag(sessionId, callId, realOwner, 91);

			contextHandlerInternals.adoptPiFallbackTags(
				db,
				sessionId,
				tagger,
				new Map(),
				{
					messages: [assistantToolCall(callId, "Read", {}, 90)],
					resolveStableId: () => realOwner,
				},
			);

			// The real-id survivor and its pending op keep the tag identity already
			// emitted by the racing pass.
			expect(readTagRow(db, sessionId, 90)).toBeUndefined();
			expect(readTagRow(db, sessionId, 91)?.status).toBe("active");
			expect(getPendingOps(db, sessionId).map((op) => op.tagId)).toEqual([91]);
		} finally {
			closeQuietly(db);
		}
	});

	it("skips a no-timestamp fallback owner instead of rekeying it", () => {
		const db = createTestDb();
		try {
			const sessionId = "ses-pi-tool-owner-no-ts";
			const tagger = createTagger();
			const callId = "call-no-ts";
			// No-timestamp synthetic owner form: pi-msg-${index}-${role} (no ts segment).
			const piOwner = "pi-msg-0-assistant";
			insertTag(db, sessionId, callId, "tool", 10, 95, 0, "Read", 0, piOwner);
			tagger.bindToolTag(sessionId, callId, piOwner, 95);

			contextHandlerInternals.adoptPiFallbackTags(
				db,
				sessionId,
				tagger,
				new Map(),
				{
					messages: [assistantToolCall(callId, "Read", {}, 90)],
					resolveStableId: () => "entry-no-ts",
				},
			);

			// Unmatchable by (ts,callID) → left as-is, never wrong-rekeyed.
			expect(readTagRow(db, sessionId, 95)?.toolOwnerMessageId).toBe(piOwner);
			expect(
				tagger.getToolTag(sessionId, callId, "entry-no-ts"),
			).toBeUndefined();
		} finally {
			closeQuietly(db);
		}
	});

	it("prepares tool owners outside the writer even if discovery found no synthetic owners", () => {
		const db = createTestDb();
		try {
			const sessionId = "ses-pi-tool-owner-cheap-gate";
			const tagger = createTagger();
			// Only a real-owner tool tag exists — no pi-msg-* owners to migrate.
			insertTag(
				db,
				sessionId,
				"call-real",
				"tool",
				10,
				96,
				0,
				"Read",
				0,
				"entry-real",
			);
			// A sibling can add a synthetic tool-owner tag before BEGIN. Prepare
			// assistant/call identities even when no such tag is visible yet, so
			// resolving the new tag needs no branch walk while holding the writer.
			expect(hasPiFallbackToolOwnerTags(db, sessionId)).toBe(false);

			let resolverCalls = 0;
			contextHandlerInternals.adoptPiFallbackTags(
				db,
				sessionId,
				tagger,
				new Map(),
				{
					messages: [assistantToolCall("call-real", "Read", {}, 90)],
					resolveStableId: () => {
						expect(db.inTransaction).toBe(false);
						resolverCalls += 1;
						return "entry-real";
					},
				},
			);

			expect(resolverCalls).toBe(1);
		} finally {
			closeQuietly(db);
		}
	});
});

describe("registerPiContextHandler", () => {
	afterEach(() => {
		__resetMessageIndexAsyncForTests();
		clearModelsDevCache();
		clearContextHandlerSession("ses-context");
		clearContextHandlerSession("ses-sticky-context");
		clearAutoSearchForPiSession("ses-context");
		clearAutoSearchForPiSession("ses-sticky-context");
	});

	it("awaits only the requested session's in-flight historian", async () => {
		let resolveA!: () => void;
		let resolveB!: () => void;
		const historianA = new Promise<void>((resolve) => {
			resolveA = resolve;
		});
		const historianB = new Promise<void>((resolve) => {
			resolveB = resolve;
		});
		const restoreA = contextHandlerInternals.setInFlightHistorianForTests(
			"ses-drain-a",
			historianA,
		);
		const restoreB = contextHandlerInternals.setInFlightHistorianForTests(
			"ses-drain-b",
			historianB,
		);
		let sessionADrained = false;
		const drainA = awaitInFlightHistorians("ses-drain-a").then(() => {
			sessionADrained = true;
		});

		try {
			resolveB();
			await awaitInFlightHistorians("ses-drain-b");
			expect(sessionADrained).toBe(false);

			resolveA();
			await drainA;
			expect(sessionADrained).toBe(true);
		} finally {
			resolveA();
			resolveB();
			restoreA();
			restoreB();
		}
	});

	it("does not reset Pi model-specific state when canonical and native alias spellings flip", async () => {
		const db = createTestDb();
		const sessionId = "ses-pi-model-alias-switch";
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, { db });
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			const baseContext = {
				...fakeContext(sessionId),
				model: { provider: "openai", id: "gpt-5.6-sol" },
			};

			// Record the initial model before populating session metadata; only a
			// genuine model change may clear this metadata.
			recordPiLiveModel(sessionId, "openai/gpt-5.6-sol");
			await handler(
				{ messages: [userMessage("warm", 1)] as never[] },
				baseContext as never,
			);
			updateSessionMeta(db, sessionId, {
				lastContextPercentage: 61,
				lastInputTokens: 61_000,
				clearedReasoningThroughTag: 7,
			});
			incrementHistorianFailure(db, sessionId, "retain across alias flip");
			recordOverflowDetected(db, sessionId, 64_000, "openai/gpt-5.6-sol");

			await handler({ messages: [userMessage("native alias", 2)] as never[] }, {
				...baseContext,
				model: { provider: "openai-codex", id: "gpt-5.6-sol" },
			} as never);
			let meta = getOrCreateSessionMeta(db, sessionId);
			expect(meta.clearedReasoningThroughTag).toBe(7);
			expect(
				getHistorianFailureState(db, sessionId).failureCount,
			).toBeGreaterThan(0);
			expect(getOverflowState(db, sessionId).detectedContextLimit).toBe(64_000);

			updateSessionMeta(db, sessionId, {
				lastContextPercentage: 62,
				lastInputTokens: 62_000,
				clearedReasoningThroughTag: 8,
			});
			await handler(
				{ messages: [userMessage("canonical alias", 3)] as never[] },
				baseContext as never,
			);
			meta = getOrCreateSessionMeta(db, sessionId);
			expect(meta.clearedReasoningThroughTag).toBe(8);
			expect(
				getHistorianFailureState(db, sessionId).failureCount,
			).toBeGreaterThan(0);
			expect(getOverflowState(db, sessionId).detectedContextLimit).toBe(64_000);
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("evicts the least-recently-tracked session's per-session caches past the cap", () => {
		// Register a victim session with observable per-session state, then track
		// >100 newer sessions so the victim is evicted via clearContextHandlerSession.
		const victim = "ses-evict-victim";
		setPiChannel1Baseline(victim, {
			baselineU: 0,
			baselineT: 0,
			turnDeltaU: 0,
			turnDeltaT: 0,
			usableWindow: 128_000,
			realUserTurnCount: 1,
			baselineGeneration: 1,
			computedAt: 1,
			evaluable: true,
			generationInvalidated: false,
			baselineParts: [],
			contentSignature: "fixture",
			reducedSinceRefresh: false,
			oldestReclaimableToolTags: [],
		});
		trackSessionForProject("proj-evict", victim);
		expect(getPiChannel1Baseline(victim)).toBeDefined();

		// 100 newer sessions push the victim past the cap (it was tracked first).
		for (let i = 0; i < 100; i++) {
			trackSessionForProject("proj-evict", `ses-evict-${i}`);
		}

		// Victim's per-session Channel 1 baseline was cleared by eviction
		// (clearContextHandlerSession → clearPiChannel1State).
		expect(getPiChannel1Baseline(victim)).toBeUndefined();

		// Cleanup the survivors.
		clearContextHandlerSession(victim);
		for (let i = 0; i < 100; i++) clearContextHandlerSession(`ses-evict-${i}`);
	});

	it("schedules first-touch message index reconciliation", async () => {
		// Another test file in the same process may have activated the Pi entry,
		// which arms the module-global boot-quiet gate and defers background
		// lanes by two minutes. Reconciliation timing is what this test asserts,
		// so neutralize the gate explicitly.
		setBootQuietPeriodForTests(null);
		const db = createTestDb();
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			const messages = [userMessage("hello", 1)] as never[];

			await handler({ messages }, fakeContext("ses-context") as never);
			const deadline = Date.now() + 20_000;
			while (!isSessionReconciled("ses-context") && Date.now() < deadline) {
				await new Promise((resolve) => setTimeout(resolve, 10));
			}

			if (!isSessionReconciled("ses-context"))
				throw new Error(
					"watchdog waiting for initial Pi message index reconciliation",
				);
		} finally {
			closeQuietly(db);
		}
	});

	it("resolves per-project options via resolveForProject using the pass cwd", async () => {
		// Council #4 (project-config bleed on /cd): a Pi process can switch
		// projects mid-session; the context handler must resolve options from the
		// CURRENT pass cwd, not the launch-cwd base options. We assert the
		// resolver is consulted with ctx.cwd and that its returned options win.
		const db = createTestDb();
		try {
			const fake = createFakePi();
			const seenDirs: string[] = [];
			const switchedDir = "/tmp/switched-project-abc";
			registerPiContextHandler(fake.pi as never, {
				db,
				resolveForProject: (dir: string) => {
					seenDirs.push(dir);
					return { db, smartDrops: true };
				},
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] } | undefined>;
			const messages = [userMessage("hello", 1)] as never[];

			await handler(
				{ messages },
				fakeContext("ses-switch", switchedDir) as never,
			);

			// The resolver was consulted with the pass's cwd.
			expect(seenDirs).toContain(switchedDir);
		} finally {
			closeQuietly(db);
		}
	});

	it("replays dropped text and every tool drop mode from the dropped-only target slice", async () => {
		const db = createTestDb();
		const sessionId = "ses-pi-dropped-only-replay";
		const entryIds = [
			"entry-drop-text",
			"entry-full-call",
			"entry-full-result",
			"entry-truncated-call",
			"entry-truncated-result",
			"entry-edit-call",
			"entry-edit-result",
			"entry-active-text",
		];
		const buildMessages = () => [
			userMessage("drop this text", 1),
			assistantToolCall("call-full", "Read", { filePath: "/tmp/full.ts" }, 2),
			toolResultMessage("call-full", "full tool output", 3),
			assistantToolCall(
				"call-truncated",
				"Read",
				{ filePath: "/tmp/truncated.ts" },
				4,
			),
			toolResultMessage("call-truncated", "truncated tool output", 5),
			assistantToolCall(
				"call-edit",
				"edit",
				{
					filePath: "/tmp/edit.ts",
					oldString: "old region ".repeat(40),
					newString: "new region ".repeat(40),
				},
				6,
			),
			toolResultMessage("call-edit", "edit tool output", 7),
			userMessage("keep this active", 8),
		];
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, { db });
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			const firstMessages = buildMessages();
			await handler(
				{ messages: firstMessages as never[] },
				fakeContext(sessionId, process.cwd(), entryIds, firstMessages) as never,
			);

			const tags = getTagsBySession(db, sessionId);
			const droppedText = tags.find(
				(tag) => tag.messageId === "entry-drop-text:p0",
			);
			const activeText = tags.find(
				(tag) => tag.messageId === "entry-active-text:p0",
			);
			const fullTool = tags.find(
				(tag) => tag.toolOwnerMessageId === "entry-full-call",
			);
			const truncatedTool = tags.find(
				(tag) => tag.toolOwnerMessageId === "entry-truncated-call",
			);
			const editTool = tags.find(
				(tag) => tag.toolOwnerMessageId === "entry-edit-call",
			);
			if (
				!droppedText ||
				!activeText ||
				!fullTool ||
				!truncatedTool ||
				!editTool
			) {
				throw new Error("missing replay fixture tags");
			}
			for (const tag of [droppedText, fullTool, truncatedTool, editTool]) {
				updateTagStatus(db, sessionId, tag.tagNumber, "dropped");
			}
			updateTagDropMode(db, sessionId, fullTool.tagNumber, "full");
			updateTagDropMode(db, sessionId, truncatedTool.tagNumber, "truncated");
			updateTagDropMode(db, sessionId, editTool.tagNumber, "edit_marker");

			const replayMessages = buildMessages();
			// A legacy full-drop row may change from skeleton to removal only on a priced pass.
			signalPiPendingMaterialization(sessionId);
			const result = await handler(
				{ messages: replayMessages as never[] },
				fakeContext(
					sessionId,
					process.cwd(),
					entryIds,
					replayMessages,
				) as never,
			);
			const output = result.messages as unknown as ReturnType<
				typeof buildMessages
			>;
			const truncatedSentinel = `[dropped §${truncatedTool.tagNumber}§]`;
			const editSentinel = `[dropped §${editTool.tagNumber}§]`;
			const toolArguments = (index: number): Record<string, unknown> => {
				const content = (output[index] as { content?: unknown }).content;
				if (!Array.isArray(content))
					throw new Error(`message ${index} has no content`);
				const call = content.find(
					(part) =>
						typeof part === "object" &&
						part !== null &&
						(part as { type?: unknown }).type === "toolCall",
				) as { arguments?: Record<string, unknown> } | undefined;
				return call?.arguments ?? {};
			};

			expect(textOf(output[0])).toBe(`[dropped §${droppedText.tagNumber}§]`);
			expect(output).toHaveLength(6);
			expect(toolArguments(1)).toEqual({ dropped: truncatedSentinel });
			expect(textOf(output[2])).toBe(truncatedSentinel);
			expect(toolArguments(3).filePath).toBe("/tmp/edit.ts");
			expect(String(toolArguments(3).oldString)).toEndWith("...[truncated]");
			expect(textOf(output[4])).toBe(editSentinel);
			expect(textOf(output[5])).toBe(
				`§${activeText.tagNumber}§ keep this active`,
			);
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("preserves Channel 1 crossing state when a baseline refresh sees a smaller tail", async () => {
		const db = createTestDb();
		try {
			const sessionId = "ses-pi-band-reset";
			setLastNudgeUndropped(db, sessionId, 80_000);
			setChannel1NudgeState(db, sessionId, { level: "urgent", ordinal: 12 });

			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] } | undefined>;

			await handler(
				{ messages: [userMessage("hello", 1)] as never[] },
				fakeContext(sessionId) as never,
			);

			// The next tool-result decision observes a lower band and rearms it.
			// Clearing here would turn the same post-reduce band into a full crossing.
			expect(getLastNudgeUndropped(db, sessionId)).toBe(80_000);
			expect(getChannel1NudgeState(db, sessionId)).toEqual({
				level: "urgent",
				ordinal: 12,
			});
			expect(
				db
					.prepare(
						"SELECT last_nudge_level FROM session_meta WHERE session_id = ?",
					)
					.get(sessionId),
			).toEqual({ last_nudge_level: '{"level":"urgent","ordinal":12}' });
		} finally {
			closeQuietly(db);
		}
	});

	it("clears stale compartmentInProgress on first context pass after restart", async () => {
		const db = createTestDb();
		try {
			const sessionId = "ses-pi-zombie-historian";
			clearContextHandlerSession(sessionId);
			updateSessionMeta(db, sessionId, { compartmentInProgress: true });
			expect(getOrCreateSessionMeta(db, sessionId).compartmentInProgress).toBe(
				true,
			);

			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				historian: {
					runner: {} as SubagentRunner,
					model: "test/historian",
					historianChunkTokens: 8000,
					executeThresholdPercentage: 65,
				},
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			const messages = [userMessage("hello", 1)] as never[];
			const ctx = {
				...fakeContext(sessionId),
				getContextUsage: () => ({
					tokens: 1000,
					percent: 1,
					contextWindow: 100_000,
				}),
			};

			await handler({ messages }, ctx as never);

			expect(getOrCreateSessionMeta(db, sessionId).compartmentInProgress).toBe(
				false,
			);
		} finally {
			clearContextHandlerSession("ses-pi-zombie-historian");
			closeQuietly(db);
		}
	});

	it("resets stale persisted pressure on first context pass after restart", async () => {
		const db = createTestDb();
		const sessionId = "ses-pi-stale-pressure-restart";
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				protectedTags: 0,
				scheduler: { executeThresholdPercentage: 65 },
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			const messages = [
				userMessage("keep", 1),
				assistantMessage("do not drop on live low pressure", 2),
			] as never[];

			await handler({ messages }, fakeContext(sessionId) as never);
			queuePendingOp(db, sessionId, 2, "drop");
			updateSessionMeta(db, sessionId, {
				lastResponseTime: Date.now(),
				cacheTtl: "59m",
				lastContextPercentage: 92,
				lastInputTokens: 92_000,
			});
			clearContextHandlerSession(sessionId);

			const ctx = {
				...fakeContext(sessionId),
				getContextUsage: () => ({
					tokens: 1_000,
					percent: 1,
					contextWindow: 100_000,
				}),
			};
			const result = await handler({ messages }, ctx as never);

			expect(textOf(result.messages[1] as never)).toContain(
				"do not drop on live low pressure",
			);
			const meta = getOrCreateSessionMeta(db, sessionId);
			expect(meta.lastContextPercentage).toBe(0);
			expect(meta.lastInputTokens).toBe(0);
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("resets stale persisted pressure when Pi switches models", async () => {
		const db = createTestDb();
		const sessionId = "ses-pi-stale-pressure-model-switch";
		try {
			const fake = createFakePi();
			recordPiLiveModel(sessionId, "anthropic/old-model");
			registerPiContextHandler(fake.pi as never, {
				db,
				protectedTags: 0,
				scheduler: { executeThresholdPercentage: 65 },
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			const messages = [
				userMessage("keep", 1),
				assistantMessage("do not drop after model switch", 2),
			] as never[];

			await handler({ messages }, fakeContext(sessionId) as never);
			queuePendingOp(db, sessionId, 2, "drop");
			updateSessionMeta(db, sessionId, {
				lastResponseTime: Date.now(),
				cacheTtl: "59m",
				lastContextPercentage: 88,
				lastInputTokens: 88_000,
				observedSafeInputTokens: 88_000,
				cacheAlertSent: true,
			});
			recordPiLiveModel(sessionId, "anthropic/old-model");

			const ctx = {
				...fakeContext(sessionId),
				model: { provider: "anthropic", id: "new-model" },
				getContextUsage: () => ({
					tokens: 2_000,
					percent: 2,
					contextWindow: 200_000,
				}),
			};
			const result = await handler({ messages }, ctx as never);

			expect(textOf(result.messages[1] as never)).toContain(
				"do not drop after model switch",
			);
			const meta = getOrCreateSessionMeta(db, sessionId);
			expect(meta.lastContextPercentage).toBe(0);
			expect(meta.lastInputTokens).toBe(0);
			expect(meta.observedSafeInputTokens).toBe(0);
			expect(meta.cacheAlertSent).toBe(false);
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("tags user, assistant, and toolResult messages through the Pi adapter", async () => {
		const db = createTestDb();
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;

			const result = await handler(
				{
					messages: [
						userMessage("hello", 1),
						assistantMessage("answer", 2),
						toolResultMessage("call-1", "tool output", 3),
						userMessage("next", 4),
					] as never[],
				},
				fakeContext("ses-context") as never,
			);

			expect(textOf(result.messages[0] as never)).toMatch(/^§1§ hello/);
			expect(textOf(result.messages[1] as never)).toMatch(/^§2§ answer/);
			expect(textOf(result.messages[2] as never)).toMatch(/^§3§ tool output/);
			expect(
				getTagsBySession(db, "ses-context").map((tag) => tag.type),
			).toEqual(["message", "message", "tool", "message"]);
		} finally {
			closeQuietly(db);
		}
	});

	it("replays a queued-pending-op defer pass byte-identically while reading queue state for U", async () => {
		const db = createTestDb();
		const sessionId = "ses-pi-pending-read-gate";
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				protectedTags: 0,
				scheduler: { executeThresholdPercentage: 80 },
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			// Prose is not in U (#954), so the queued drop is an old tool output.
			// Three newer, larger outputs keep it outside the protection window.
			const runDeferPass = async () => {
				const messages = [
					userMessage("keep user", 1),
					assistantToolCall("call-queued", "read", { path: "queued" }, 2),
					toolResultMessage("call-queued", "queued output ".repeat(300), 3),
					...[1, 2, 3].flatMap((index) => [
						assistantToolCall(
							`call-fresh-${index}`,
							"read",
							{ path: `fresh-${index}` },
							2 + index * 2,
						),
						toolResultMessage(
							`call-fresh-${index}`,
							"fresh output ".repeat(8_000),
							3 + index * 2,
						),
					]),
					userMessage("next", 10),
				] as never[];
				return handler(
					{ messages },
					fakeContext(
						sessionId,
						process.cwd(),
						messages.map((_, index) => `entry-${index}`),
						messages as never,
					) as never,
				);
			};

			await runDeferPass();
			const baseline = await runDeferPass();
			const baselineBytes = JSON.stringify(baseline.messages);
			const baselineHygiene = getPiChannel1Baseline(sessionId);
			const pendingTag = getTagsBySession(db, sessionId).find(
				(tag) => tag.type === "tool" && tag.messageId === "call-queued",
			);
			if (!pendingTag) throw new Error("expected tool tag to queue");
			queuePendingOp(db, sessionId, pendingTag.tagNumber, "drop");
			updateSessionMeta(db, sessionId, {
				lastResponseTime: Date.now(),
				cacheTtl: "59m",
			});

			const originalPrepare = db.prepare.bind(db);
			let pendingOpsReads = 0;
			db.prepare = ((sql: string) => {
				if (sql.includes("FROM pending_ops")) pendingOpsReads += 1;
				return originalPrepare(sql);
			}) as typeof db.prepare;
			let queued: { messages: never[] };
			try {
				queued = await runDeferPass();
			} finally {
				db.prepare = originalPrepare as typeof db.prepare;
			}

			expect(JSON.stringify(queued.messages)).toBe(baselineBytes);
			expect(pendingOpsReads).toBe(1);
			const queuedHygiene = getPiChannel1Baseline(sessionId);
			expect(queuedHygiene?.baselineU).toBe(baselineHygiene?.baselineU);
			expect(queuedHygiene?.turnDeltaU).toBeLessThan(
				baselineHygiene?.turnDeltaU ?? 0,
			);
			expect(getPendingOps(db, sessionId)).toHaveLength(1);
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	for (const historianRunning of [false, true]) {
		it(`holds execute-only queued drops byte-identically with historian=${historianRunning}`, async () => {
			const db = createTestDb();
			const sessionId = `ride-only-pi-${historianRunning}`;
			let restoreHistorian: (() => void) | undefined;
			try {
				const fake = createFakePi();
				registerPiContextHandler(fake.pi as never, { db, protectedTags: 0 });
				const handler = fake.handlers.get("context") as (
					event: { messages: never[] },
					ctx: never,
				) => Promise<{ messages: never[] }>;
				const ctx = {
					...fakeContext(sessionId),
					getContextUsage: () => ({
						tokens: 70000,
						percent: 70,
						contextWindow: 100000,
					}),
				};
				const pass = () =>
					handler(
						{
							messages: [
								userMessage("keep user", 1),
								assistantMessage("hold assistant", 2),
							] as never[],
						},
						ctx as never,
					);
				await pass();
				const baseline = await pass();
				queuePendingOp(db, sessionId, 2, "drop");
				if (historianRunning)
					restoreHistorian =
						contextHandlerInternals.setInFlightHistorianForTests(
							sessionId,
							new Promise(() => undefined),
						);
				const result = await pass();
				expect(JSON.stringify(result.messages)).toBe(
					JSON.stringify(baseline.messages),
				);
				expect(getPendingOps(db, sessionId)).toHaveLength(1);
			} finally {
				restoreHistorian?.();
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});
	}

	for (const [isSubagent, thinking] of [
		[true, false],
		[true, true],
		[false, false],
	] as const) {
		it(`issue 643 retires old skeletons only on subagent rebuilds (subagent=${isSubagent}, thinking=${thinking})`, async () => {
			const db = createTestDb();
			const sessionId = `skeleton-retirement-${isSubagent}-${thinking}`;
			try {
				getOrCreateSessionMeta(db, sessionId);
				updateSessionMeta(db, sessionId, {
					isSubagent,
					lastResponseTime: Date.now(),
					cacheTtl: "59m",
				});
				const fake = createFakePi();
				registerPiContextHandler(fake.pi as never, {
					db,
					protectedTags: 0,
					heuristics: { keepReasoningTokens: 100000 },
				});
				const handler = fake.handlers.get("context") as (
					event: { messages: never[] },
					ctx: never,
				) => Promise<{ messages: never[] }>;
				let passTokens = 20000;
				const ctx = {
					...fakeContext(sessionId),
					getContextUsage: () => ({
						tokens: passTokens,
						percent: passTokens / 1000,
						contextWindow: 100000,
					}),
				};
				const source = [
					userMessage("work", 1),
					...Array.from({ length: 60 }, (_, i) => [
						{
							role: "assistant",
							timestamp: 2 + i * 2,
							content: [
								...(thinking && i === 0
									? [
											{
												type: "thinking",
												thinking: "signed thought",
												thinkingSignature: "signature",
											},
										]
									: []),
								{
									type: "toolCall",
									id: `call-${i}`,
									name: "bash",
									arguments: { command: `echo ${i}` },
								},
							],
						},
						{
							role: "toolResult",
							toolCallId: `call-${i}`,
							toolName: "bash",
							timestamp: 3 + i * 2,
							content: [{ type: "text", text: `output ${i}` }],
						},
					]).flat(),
					userMessage("continue", 200),
				];
				const pass = () =>
					handler(
						{ messages: structuredClone(source) as never[] },
						ctx as never,
					);
				await pass();
				const tags = getTagsBySession(db, sessionId).filter(
					(tag) => tag.type === "tool",
				);
				expect(tags).toHaveLength(60);
				for (const tag of tags) {
					updateTagStatus(db, sessionId, tag.tagNumber, "dropped");
					updateTagDropMode(db, sessionId, tag.tagNumber, "skeleton_real");
				}
				if (thinking) {
					expect(tags[0].toolOwnerMessageId).toBeTruthy();
					addMergedReasoningStrippedIds(db, sessionId, [
						thinkingBindingRecoveryFrozenId(tags[0].toolOwnerMessageId!),
					]);
				}
				const modes = () =>
					getTagsBySession(db, sessionId)
						.filter((tag) => tag.type === "tool")
						.map((tag) => tag.dropMode);
				await pass();
				expect(modes()).toEqual(Array(60).fill("skeleton_real"));
				passTokens = 70000;
				if (!isSubagent) signalPiPendingMaterialization(sessionId);
				const rebuilt = (await pass()).messages;
				expect(modes()).toEqual(
					isSubagent
						? [...Array(40).fill("full"), ...Array(20).fill("skeleton_real")]
						: Array(60).fill("skeleton_real"),
				);
				if (isSubagent) {
					const calls = (
						rebuilt as Array<{
							content?: Array<{ type?: string; id?: string }>;
						}>
					)
						.flatMap((message) =>
							Array.isArray(message.content) ? message.content : [],
						)
						.filter((part) => part.type === "toolCall");
					expect(calls.map((part) => part.id)).toEqual(
						Array.from({ length: 20 }, (_, i) => `call-${i + 40}`),
					);
					passTokens = 20000;
					expect(JSON.stringify((await pass()).messages)).toBe(
						JSON.stringify(rebuilt),
					);
				}
			} finally {
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});
	}

	for (const [name, isSubagent, tokens, queued, applies] of [
		["subagent execute drains queued drops", true, 70000, true, true],
		[
			"primary execute holds briefly before bounded reclaim",
			false,
			70000,
			true,
			false,
		],
		["subagent defer holds queued drops", true, 20000, true, false],
		["subagent empty execute is byte-identical", true, 70000, false, false],
	] as const) {
		it(`issue 619 ${name}`, async () => {
			const db = createTestDb();
			const sessionId = `issue-619-${name}`;
			try {
				getOrCreateSessionMeta(db, sessionId);
				updateSessionMeta(db, sessionId, {
					isSubagent,
					lastResponseTime: Date.now(),
					cacheTtl: "59m",
				});
				const fake = createFakePi();
				registerPiContextHandler(fake.pi as never, {
					db,
					protectedTags: 0,
					heuristics: { keepReasoningTokens: 0 },
				});
				const handler = fake.handlers.get("context") as (
					event: { messages: never[] },
					ctx: never,
				) => Promise<{ messages: never[] }>;
				let passTokens = 20000;
				const ctx = {
					...fakeContext(sessionId),
					getContextUsage: () => ({
						tokens: passTokens,
						percent: passTokens / 1000,
						contextWindow: 100000,
					}),
				};
				const pass = () =>
					handler(
						{
							messages: [
								userMessage("keep user", 1),
								assistantMessage("spent assistant", 2),
								...(applies
									? [
											assistantMessage(
												"Keep <think>issue-619-stale-thought</think> visible",
												3,
											),
											userMessage("new tail", 4),
											assistantMessage("fresh assistant", 5),
										]
									: []),
							] as never[],
						},
						ctx as never,
					);
				await pass();
				const baseline = JSON.stringify((await pass()).messages);
				if (queued) queuePendingOp(db, sessionId, 2, "drop");
				passTokens = tokens;
				const bytes = JSON.stringify((await pass()).messages);
				expect(getPendingOps(db, sessionId)).toHaveLength(
					queued && !applies ? 1 : 0,
				);
				if (applies) {
					expect(bytes).not.toBe(baseline);
					expect(bytes).not.toContain("issue-619-stale-thought");
				} else expect(bytes).toBe(baseline);
				if (!isSubagent && tokens === 70000) {
					expect(JSON.stringify((await pass()).messages)).toBe(bytes);
					const reclaimed = JSON.stringify((await pass()).messages);
					expect(reclaimed).not.toBe(bytes);
					expect(getPendingOps(db, sessionId)).toHaveLength(0);
					expect(JSON.stringify((await pass()).messages)).toBe(reclaimed);
				} else {
					for (let replay = 0; replay < 3; replay++)
						expect(JSON.stringify((await pass()).messages)).toBe(bytes);
				}
			} finally {
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});
	}

	it("applies and drains pending drops for the session", async () => {
		const db = createTestDb();
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				// Disable protection so the immediate drop on tag #2 actually
				// materializes; otherwise the schema default (20) defers the
				// drop because tag #2 is in the protected window.
				protectedTags: 0,
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;

			// Force scheduler to "execute" by pushing usage above the
			// default 65% threshold. Pi pending-ops materialization is
			// gated on schedulerDecision === "execute" || forceMaterialization
			// (mirrors OpenCode); without an over-threshold context, the
			// scheduler returns "defer" and drops correctly stay queued.
			const overThresholdCtx = {
				...fakeContext("ses-context"),
				getContextUsage: () => ({
					tokens: 70_000,
					percent: 70,
					contextWindow: 100_000,
				}),
			};
			await handler(
				{
					messages: [
						userMessage("keep user", 1),
						assistantMessage("drop assistant", 2),
					] as never[],
				},
				overThresholdCtx as never,
			);
			queuePendingOp(db, "ses-context", 2, "drop");
			signalPiPendingMaterialization("ses-context");
			const result = await handler(
				{
					messages: [
						userMessage("keep user", 1),
						assistantMessage("drop assistant", 2),
					] as never[],
				},
				overThresholdCtx as never,
			);

			expect(textOf(result.messages[1] as never)).toBe("[dropped §2§]");
			expect(getPendingOps(db, "ses-context")).toEqual([]);
			expect(
				getPiChannel1Baseline("ses-context")?.agentDropsAppliedThisPass,
			).toBe(true);

			await handler(
				{
					messages: [
						userMessage("keep user", 1),
						assistantMessage("drop assistant", 2),
					] as never[],
				},
				overThresholdCtx as never,
			);
			expect(
				getPiChannel1Baseline("ses-context")?.agentDropsAppliedThisPass,
			).toBe(false);
		} finally {
			closeQuietly(db);
		}
	});

	it("injects deferred-note text into the latest new user message", async () => {
		const db = createTestDb();
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			addNote(db, "session", {
				sessionId: "ses-context",
				content: "Remember to update docs.",
			});

			const triggerMsg = userMessage("trigger turn", 1);
			const newMsg = userMessage("new turn", 2);
			await handler(
				{ messages: [triggerMsg] as never[] },
				fakeContext(
					"ses-context",
					process.cwd(),
					["entry-trigger"],
					[triggerMsg],
				) as never,
			);
			// Arm after the prior user was served; initial rebuilds may deliver immediately.
			onNoteTrigger(db, "ses-context", "historian_complete");
			const result = await handler(
				{ messages: [newMsg] as never[] },
				fakeContext(
					"ses-context",
					process.cwd(),
					["entry-new"],
					[newMsg],
				) as never,
			);

			expect(textOf(result.messages[0] as never)).toContain(
				'<instruction name="deferred_notes">',
			);
			expect(textOf(result.messages[0] as never)).toContain(
				"0 notes ready, 1 active",
			);
		} finally {
			closeQuietly(db);
		}
	});

	it("delivers a pending note on a Pi rebuild and replays identical bytes on defer", async () => {
		const db = createTestDb();
		const sessionId = "ses-pi-note-rebuild";
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, { db });
			const pass = async (earlier = false) => {
				const messages = [
					userMessage(
						earlier ? "earlier user" : "latest real user",
						earlier ? 0 : 1,
					),
				];
				const handler = fake.handlers.get("context") as (
					event: { messages: never[] },
					ctx: never,
				) => Promise<{ messages: never[] }>;
				return (
					await handler(
						{ messages: messages as never[] },
						fakeContext(
							sessionId,
							process.cwd(),
							[earlier ? "entry-earlier" : "entry-latest"],
							messages,
						) as never,
					)
				).messages;
			};
			await pass(true);
			appendAutoSearchHintDecision(db, sessionId, {
				messageId: "entry-latest",
				decision: "hint",
				text: "\n\n<ctx-search-hint>saved recall</ctx-search-hint>",
			});
			addNote(db, "session", { sessionId, content: "Rebuild reminder" });
			onNoteTrigger(db, sessionId, "historian_complete");
			setPersistedNoteNudgeTriggerMessageId(db, sessionId, "entry-latest");
			signalPiPendingMaterialization(sessionId);
			const rebuilt = await pass();
			expect(textOf(rebuilt[0] as never)).toContain("deferred_notes");
			expect(textOf(rebuilt[0] as never)).toContain("ctx-search-hint");
			expect(await pass()).toEqual(rebuilt);
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("does not append a late note trigger to a served Pi user, including after restart", async () => {
		const db = createTestDb();
		const sessionId = "ses-pi-late-note";
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, { db });
			const pass = async (fresh = false) => {
				const messages = [userMessage("already on the wire", 1)];
				const ids = ["entry-served"];
				if (fresh) {
					messages.push(userMessage("new work", 2));
					ids.push("entry-new");
				}
				const handler = fake.handlers.get("context") as (
					event: { messages: never[] },
					ctx: never,
				) => Promise<{ messages: never[] }>;
				return (
					await handler(
						{ messages: messages as never[] },
						fakeContext(sessionId, process.cwd(), ids, messages) as never,
					)
				).messages;
			};
			const served = await pass();
			addNote(db, "session", { sessionId, content: "Late reminder" });
			onNoteTrigger(db, sessionId, "historian_complete");
			setPersistedNoteNudgeTriggerMessageId(db, sessionId, "entry-old-trigger");
			expect(await pass()).toEqual(served);
			signalPiPendingMaterialization(sessionId);
			expect(await pass()).toEqual(served);
			clearContextHandlerSession(sessionId);
			registerPiContextHandler(fake.pi as never, { db });
			expect(await pass()).toEqual(served);
			expect(getNoteNudgeAnchors(db, sessionId)).toEqual([]);
			const delivered = await pass(true);
			expect(delivered[0]).toEqual(served[0]);
			expect(textOf(delivered[1] as never)).toContain("deferred_notes");
			expect(await pass(true)).toEqual(delivered);
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("replays sticky note nudges idempotently across passes", async () => {
		const db = createTestDb();
		try {
			const sessionId = "ses-sticky-context";
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			addNote(db, "session", {
				sessionId,
				content: "Sticky reminder.",
			});
			const triggerMsg = userMessage("trigger turn", 1);
			const newMsg = userMessage("new turn", 2);
			await handler(
				{ messages: [triggerMsg] as never[] },
				fakeContext(
					sessionId,
					process.cwd(),
					["entry-trigger"],
					[triggerMsg],
				) as never,
			);
			onNoteTrigger(db, sessionId, "historian_complete");
			await handler(
				{ messages: [newMsg] as never[] },
				fakeContext(sessionId, process.cwd(), ["entry-new"], [newMsg]) as never,
			);

			const result = await handler(
				{ messages: [newMsg] as never[] },
				fakeContext(sessionId, process.cwd(), ["entry-new"], [newMsg]) as never,
			);
			const onceMore = await handler(
				{ messages: result.messages },
				fakeContext(
					sessionId,
					process.cwd(),
					["entry-new"],
					[result.messages[0] as never],
				) as never,
			);

			expect(
				textOf(result.messages[0] as never).match(/deferred_notes/g),
			).toHaveLength(1);
			expect(
				textOf(onceMore.messages[0] as never).match(/deferred_notes/g),
			).toHaveLength(1);
			// The replayed delivery must be the exact bytes that were delivered:
			// the text is stored with its anchor and never recomputed, so a later
			// pass cannot pick a different note and bust the prompt cache.
			expect(textOf(onceMore.messages[0] as never)).toBe(
				textOf(result.messages[0] as never),
			);
		} finally {
			closeQuietly(db);
		}
	});

	it("appends an auto-search hint to the latest user message when the threshold is met", async () => {
		const db = createTestDb();
		const snapshot = spyOn(
			embeddingModule,
			"getProjectEmbeddingSnapshot",
		).mockImplementation(autoSearchTestSnapshot);
		const spy = spyOn(searchModule, "searchAutoHint").mockImplementation(
			async () =>
				[
					{
						source: "memory",
						content: "Relevant Pi search wiring",
						score: 0.9,
						memoryId: 1,
						category: "WORKFLOW_RULES",
						matchType: "fts",
					},
				] as never,
		);
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				autoSearch: {
					enabled: true,
					scoreThreshold: 0.6,
					minPromptChars: 10,
					memoryEnabled: true,
					embeddingEnabled: false,
					gitCommitsEnabled: false,
				},
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;

			const msg = userMessage("explain pi search wiring", 1);
			const result = await handler(
				{ messages: [msg] as never[] },
				fakeContext("ses-context", process.cwd(), ["entry-1"], [msg]) as never,
			);

			expect(spy).toHaveBeenCalledTimes(1);
			expect(textOf(result.messages[0] as never)).toContain(
				"<ctx-search-hint>",
			);
		} finally {
			snapshot.mockRestore();
			spy.mockRestore();
			closeQuietly(db);
		}
	});

	it("clearContextHandlerSession preserves persisted auto-search decisions", async () => {
		const db = createTestDb();
		const snapshot = spyOn(
			embeddingModule,
			"getProjectEmbeddingSnapshot",
		).mockImplementation(autoSearchTestSnapshot);
		const spy = spyOn(searchModule, "searchAutoHint").mockImplementation(
			async () => [],
		);
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				autoSearch: {
					enabled: true,
					scoreThreshold: 0.6,
					minPromptChars: 10,
					memoryEnabled: true,
					embeddingEnabled: false,
					gitCommitsEnabled: false,
				},
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;

			const msg = userMessage("explain pi search wiring", 1);
			await handler(
				{ messages: [msg] as never[] },
				fakeContext("ses-context", process.cwd(), ["entry-1"], [msg]) as never,
			);
			await handler(
				{ messages: [msg] as never[] },
				fakeContext("ses-context", process.cwd(), ["entry-1"], [msg]) as never,
			);
			clearContextHandlerSession("ses-context");
			await handler(
				{ messages: [msg] as never[] },
				fakeContext("ses-context", process.cwd(), ["entry-1"], [msg]) as never,
			);

			expect(spy).toHaveBeenCalledTimes(1);
		} finally {
			snapshot.mockRestore();
			spy.mockRestore();
			closeQuietly(db);
		}
	});

	it("delivers an unavailable smart-note warning once, not on later Pi turns", async () => {
		const db = createTestDb();
		const sessionId = "ses-pi-unavailable-once";
		try {
			const notice = addNote(db, "session", {
				sessionId,
				content:
					"Smart note #42 cannot be checked.\nCondition: CI fails\nReason: HTTP 403\nRepair the condition.",
			});
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, { db });
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			const turn = async (id: string) => {
				const msg = userMessage("next turn", 1);
				return handler(
					{ messages: [msg] as never[] },
					fakeContext(sessionId, process.cwd(), [id], [msg]) as never,
				);
			};
			await turn("entry-1");
			onNoteTrigger(db, sessionId, "historian_complete");
			const delivered = await turn("entry-2");
			expect(delivered.messages.map(textOf).join("\n")).toContain(
				"Smart note check unavailable",
			);
			expect(
				db.prepare("SELECT status FROM notes WHERE id=?").get(notice.id),
			).toEqual({
				status: "dismissed",
			});
			clearContextHandlerSession(sessionId);
			onNoteTrigger(db, sessionId, "todos_complete");
			await turn("entry-3");
			const later = await turn("entry-4");
			expect(later.messages.map(textOf).join("\n")).not.toContain(
				"Smart note check unavailable",
			);
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("replays note anchors by message id but skips new note persistence on ref failure", async () => {
		const db = createTestDb();
		const publication = observePiPublicationForTest("ses-note-ref-fail");
		try {
			const sessionId = "ses-note-ref-fail";
			clearContextHandlerSession(sessionId);
			appendNoteNudgeAnchor(
				db,
				sessionId,
				"entry-existing",
				'\n\n<instruction name="deferred_notes">existing</instruction>',
			);
			addNote(db, "session", { sessionId, content: "Fresh note should wait." });
			onNoteTrigger(db, sessionId, "historian_complete");
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			const msg = { ...userMessage("new turn", 1), id: "entry-existing" };
			const result = await handler({ messages: [msg] as never[] }, {
				...fakeContext(sessionId),
				sessionManager: { getSessionId: () => sessionId },
			} as never);

			expect(textOf(result.messages[0] as never)).toContain("existing");
			expect(getNoteNudgeAnchors(db, sessionId)).toHaveLength(1);
			publication.expect("numbers_only", "lkg_entry_ids_unavailable", 1);
		} finally {
			publication.restore();
			clearContextHandlerSession("ses-note-ref-fail");
			closeQuietly(db);
		}
	});

	it("canonicalizes Pi-native refs before cache_ttl and prompt-surface routing", async () => {
		const db = createTestDb();
		try {
			const { canonicalPiModelKey, persistPiMessageEndModelMeta } =
				await import("./index");
			const canonicalModelKey = canonicalPiModelKey(
				"openai-codex",
				"gpt-5.6-sol",
			);

			persistPiMessageEndModelMeta({
				db,
				sessionId: "ses-context",
				message: assistantMessage("done", 1, {
					provider: "openai-codex",
					model: "gpt-5.6-sol",
				}),
				cacheTtlConfig: {
					default: "5m",
					"openai/gpt-5.6-sol": "never",
				},
			});

			expect(canonicalModelKey).toBe("openai/gpt-5.6-sol");
			const meta = getOrCreateSessionMeta(db, "ses-context");
			expect(meta.cacheTtl).toBe("never");
			expect(meta.lastObservedModelKey).toBe("openai/gpt-5.6-sol");
			expect(
				resolvePromptSurface(
					{ default: "full", models: { "openai/gpt-5.6-sol": "light" } },
					canonicalModelKey,
				),
			).toEqual({ preset: "light", source: "exact" });
		} finally {
			clearContextHandlerSession("ses-context");
			closeQuietly(db);
		}
	});

	it("ignores a late older assistant model event after a newer model has been pinned", async () => {
		const db = createTestDb();
		const sessionId = "ses-pi-interleaved-model-switch";
		try {
			const { persistPiMessageEndModelMeta } = await import("./index");
			const cacheTtlConfig = {
				default: "5m",
				"anthropic/fable-5.1": "never",
			};

			persistPiMessageEndModelMeta({
				db,
				sessionId,
				message: assistantMessage("new model", 2, {
					provider: "anthropic",
					model: "fable-5.1",
				}),
				cacheTtlConfig,
			});
			persistPiMessageEndModelMeta({
				db,
				sessionId,
				message: assistantMessage("late old model", 1, {
					provider: "anthropic",
					model: "fable-5",
				}),
				cacheTtlConfig,
			});

			expect(getOrCreateSessionMeta(db, sessionId).cacheTtl).toBe("never");
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("tracks Pi observed safe input token high-water mark", async () => {
		const db = createTestDb();
		try {
			const { persistPiPressureFromMessageEnd } = await import("./index");

			await persistPiPressureFromMessageEnd({
				db,
				sessionId: "ses-pi-pressure-safe",
				message: assistantMessage("done", 1, {
					usage: { input: 80_000, cacheRead: 10_000, cacheWrite: 0 },
				}),
				piContextWindow: 200_000,
			});
			await persistPiPressureFromMessageEnd({
				db,
				sessionId: "ses-pi-pressure-safe",
				message: assistantMessage("smaller", 2, {
					usage: { input: 50_000, cacheRead: 0, cacheWrite: 0 },
				}),
				piContextWindow: 200_000,
			});

			const meta = getOrCreateSessionMeta(db, "ses-pi-pressure-safe");
			expect(meta.observedSafeInputTokens).toBe(90_000);
			expect(meta.lastInputTokens).toBe(50_000);
		} finally {
			closeQuietly(db);
		}
	});

	it("self-heals a persisted proof above an observed absolute wall", async () => {
		const db = createTestDb();
		const sessionId = "019de471-4fdc-762d-9286-624dfad0b5fe";
		try {
			const { persistPiPressureFromMessageEnd } = await import("./index");
			updateSessionMeta(db, sessionId, {
				lastContextPercentage: 48.1,
				lastInputTokens: 285_310,
				lastUsageContextLimit: 593_717,
				lastObservedModelKey: "openai/gpt-5.6-sol",
				observedSafeInputTokens: 593_717,
				cacheAlertSent: true,
			});

			await persistPiPressureFromMessageEnd({
				db,
				sessionId,
				message: assistantMessage("captured bad usage", 1, {
					provider: "openai-codex",
					model: "gpt-5.6-sol",
					usage: {
						input: 585_397,
						output: 151,
						cacheRead: 8_320,
						cacheWrite: 0,
						totalTokens: 593_868,
					},
				}),
				piContextWindow: 272_000,
				piModel: {
					provider: "openai-codex",
					id: "gpt-5.6-sol",
					maxTokens: 128_000,
				},
			});

			const meta = getOrCreateSessionMeta(db, sessionId);
			expect(meta.observedSafeInputTokens).toBe(0);
			expect(meta.lastUsageContextLimit).toBe(204_000);
			// An accepted reply can carry billing usage that exceeds one request's
			// window. Reject it as pressure as well as healing the stale proof.
			expect(meta.lastInputTokens).toBe(0);
			expect(meta.lastContextPercentage).toBe(0);
			expect(meta.cacheAlertSent).toBe(false);
		} finally {
			closeQuietly(db);
		}
	});

	it("clears a stale unkeyed detected limit from the same database after restart", async () => {
		const dir = createTestTempDirFromPath(join(tmpdir(), "mc-pi-stale-limit-"));
		const path = join(dir, "context.db");
		const sessionId = "ses-pi-stale-detected-restart";
		let db = createTestDb(path);
		try {
			recordDetectedContextLimit(db, sessionId, 131_232);
			closeQuietly(db);
			db = createTestDb(path);
			const { persistPiPressureFromMessageEnd } = await import("./index");
			const notify = mock(async () => undefined);

			await persistPiPressureFromMessageEnd({
				db,
				sessionId,
				message: assistantMessage("done", 1, {
					provider: "ninfer",
					model: "qwen3.8-27b-nvfp4",
					usage: { input: 148_241, cacheRead: 0, cacheWrite: 0 },
				}),
				piContextWindow: 200_000,
				notifyIssue: notify,
			});

			expect(getOverflowState(db, sessionId).detectedContextLimit).toBe(0);
			const meta = getOrCreateSessionMeta(db, sessionId);
			expect(meta.lastUsageContextLimit).toBe(200_000);
			expect(meta.lastContextPercentage).toBeCloseTo(
				(148_241 / 200_000) * 100,
				10,
			);
			expect(notify).not.toHaveBeenCalled();
		} finally {
			closeQuietly(db);
			rmSync(dir, { recursive: true, force: true });
		}
	});

	it("alerts once when Pi's reported context window is below observed safe tokens", async () => {
		const db = createTestDb();
		try {
			const { persistPiPressureFromMessageEnd } = await import("./index");
			// Pi resolves the window from its own runtime (piContextWindow), not
			// models.dev. Use a wrong-but-still-SANE window (30k): sub-20k values
			// are rejected by the sanity floor, so the "reported window is wrong"
			// scenario must use a value inside [20k, 3M] that is still smaller than
			// the tokens the model successfully accepted.
			updateSessionMeta(db, "ses-pi-pressure-alert", {
				observedSafeInputTokens: 80_000,
			});
			const notify = mock(async () => undefined);

			for (const inputTokens of [90_000, 120_000]) {
				await persistPiPressureFromMessageEnd({
					db,
					sessionId: "ses-pi-pressure-alert",
					message: assistantMessage("done", 1, {
						provider: "test-provider",
						model: "test-model",
						usage: { input: inputTokens, cacheRead: 0, cacheWrite: 0 },
					}),
					piContextWindow: 30_000,
					piContextWindowSource: "catalog",
					notifyIssue: notify,
				});
			}

			const meta = getOrCreateSessionMeta(db, "ses-pi-pressure-alert");
			expect(meta.cacheAlertSent).toBe(true);
			expect(meta.lastContextPercentage).toBe(100);
			expect(meta.lastUsageContextLimit).toBe(120_000);
			expect(notify).toHaveBeenCalledTimes(1);
			const warning = String(notify.mock.calls[0]?.[0]);
			expect(warning).toContain("Pi reports a context limit of 30,000 tokens");
			expect(warning).toContain(
				"this session has sent 90,000 tokens successfully",
			);
			expect(warning).toContain("larger proven value for its pressure math");
			expect(warning).toContain("contextWindow");
			expect(warning).not.toContain("Restart Pi");
		} finally {
			closeQuietly(db);
		}
	});

	it("stores an over-limit reading before the cache alert is delivered", async () => {
		const db = createTestDb();
		try {
			const { persistPiPressureFromMessageEnd } = await import("./index");
			updateSessionMeta(db, "ses-pi-record-before-alert", {
				observedSafeInputTokens: 25_000,
				lastInputTokens: 2_000,
			});
			// A notification that does not return until the test lets it.
			let releaseNotify!: () => void;
			const notifyGate = new Promise<void>((resolve) => {
				releaseNotify = resolve;
			});
			const notify = mock(() => notifyGate);

			const pending = persistPiPressureFromMessageEnd({
				db,
				sessionId: "ses-pi-record-before-alert",
				message: assistantMessage("done", 1, {
					provider: "test-provider",
					model: "test-model",
					usage: { input: 90_000, cacheRead: 0, cacheWrite: 0 },
				}),
				piContextWindow: 30_000,
				piContextWindowSource: "catalog",
				notifyIssue: notify,
			});

			// The alert is out and has not returned, yet the next context pass
			// already reads the over-limit reading.
			expect(notify).toHaveBeenCalledTimes(1);
			const meta = getOrCreateSessionMeta(db, "ses-pi-record-before-alert");
			expect(meta.lastInputTokens).toBe(90_000);
			expect(meta.lastContextPercentage).toBe(100);
			expect(meta.cacheAlertSent).toBe(true);

			releaseNotify();
			await pending;
		} finally {
			closeQuietly(db);
		}
	});

	it("uses the live model key for scheduler execute_threshold_percentage resolution", async () => {
		const db = createTestDb();
		try {
			const fake = createFakePi();
			recordPiLiveModel("ses-context", "anthropic/claude-sonnet-4-5");
			registerPiContextHandler(fake.pi as never, {
				db,
				protectedTags: 0,
				scheduler: {
					executeThresholdPercentage: {
						default: 90,
						"anthropic/claude-sonnet-4-5": 40,
					},
				},
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			const ctx = {
				...fakeContext("ses-context"),
				getContextUsage: () => ({
					tokens: 45_000,
					percent: 45,
					contextWindow: 100_000,
				}),
			};

			await handler(
				{
					messages: [
						userMessage("keep", 1),
						assistantMessage("drop", 2),
					] as never[],
				},
				ctx as never,
			);
			queuePendingOp(db, "ses-context", 2, "drop");
			const result = await handler(
				{
					messages: [
						userMessage("keep", 1),
						assistantMessage("drop", 2),
					] as never[],
				},
				ctx as never,
			);

			expect(textOf(result.messages[1] as never)).toContain("drop");
			expect(getPendingOps(db, "ses-context")).toHaveLength(1);
		} finally {
			clearContextHandlerSession("ses-context");
			closeQuietly(db);
		}
	});

	it("uses live forward pressure to execute when persisted pressure is stale", async () => {
		const db = createTestDb();
		const sessionId = "ses-forward-scheduler-floor";
		try {
			updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				protectedTags: 0,
				scheduler: { executeThresholdPercentage: 80 },
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			const buildMessages = () =>
				[
					userMessage("keep", 1),
					assistantMessage("drop when forward pressure crosses threshold", 2),
				] as never[];
			const entryIds = ["entry-1", "entry-2"];

			let messages = buildMessages();
			await handler({ messages }, {
				...fakeContext(sessionId, process.cwd(), entryIds, messages),
				getContextUsage: () => ({
					tokens: 1_000,
					percent: 1,
					contextWindow: 100_000,
				}),
			} as never);
			queuePendingOp(db, sessionId, 2, "drop");
			updateSessionMeta(db, sessionId, {
				lastResponseTime: Date.now(),
				cacheTtl: "59m",
				lastContextPercentage: 68,
				lastInputTokens: 68_000,
			});

			messages = buildMessages();
			const result = await handler({ messages }, {
				...fakeContext(sessionId, process.cwd(), entryIds, messages),
				getContextUsage: () => ({
					tokens: 85_000,
					percent: 10,
					contextWindow: 100_000,
				}),
			} as never);

			expect(textOf(result.messages[1] as never)).toBe("[dropped §2§]");
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("holds execute-only drops during historian activity and drains on force", async () => {
		async function runScenario(args: {
			sessionId: string;
			inFlightHistorian: boolean;
			inputTokens: number;
			queueDrop?: boolean;
		}) {
			const db = createTestDb();
			let restoreInFlight: (() => void) | undefined;
			try {
				updateSessionMeta(db, args.sessionId, { piStableIdScheme: 1 });
				const fake = createFakePi();
				registerPiContextHandler(fake.pi as never, {
					db,
					protectedTags: 0,
					heuristics: {},
					scheduler: { executeThresholdPercentage: 65 },
				});
				const handler = fake.handlers.get("context") as (
					event: { messages: never[] },
					ctx: never,
				) => Promise<{ messages: never[] }>;
				const entryIds = [
					"entry-user-1",
					"entry-drop",
					"entry-user-2",
					"entry-tools",
					"entry-result-a",
					"entry-result-b",
					"entry-latest",
				];
				const buildMessages = () =>
					[
						userMessage("first request", 1),
						assistantMessage("drop target", 2),
						userMessage("read twice", 3),
						{
							role: "assistant",
							content: [
								{
									type: "toolCall",
									id: "read-a",
									name: "mcp_read",
									arguments: { filePath: "src/a.ts" },
								},
								{
									type: "toolCall",
									id: "read-b",
									name: "mcp_read",
									arguments: { filePath: "src/a.ts" },
								},
							],
							timestamp: 4,
						},
						{
							...toolResultMessage("read-a", "read result", 5),
							toolName: "mcp_read",
						},
						{
							...toolResultMessage("read-b", "read result", 6),
							toolName: "mcp_read",
						},
						userMessage("latest request", 7),
					] as never[];
				const contextFor = (messages: never[], tokens = 1_000) =>
					({
						...fakeContext(args.sessionId, process.cwd(), entryIds, messages),
						getContextUsage: () => ({
							tokens,
							percent: tokens / 1000,
							contextWindow: 100_000,
						}),
					}) as never;

				let messages = buildMessages();
				await handler({ messages }, contextFor(messages, 0));

				const dropTag = getTagsBySession(db, args.sessionId).find(
					(tag) =>
						tag.type === "message" &&
						(tag.messageId === "entry-drop" ||
							tag.messageId.startsWith("entry-drop:")),
				);
				if (!dropTag) throw new Error("expected queued-drop target tag");
				if (args.queueDrop !== false)
					queuePendingOp(db, args.sessionId, dropTag.tagNumber, "drop", 1);
				updateSessionMeta(db, args.sessionId, {
					lastResponseTime: Date.now(),
					cacheTtl: "59m",
					lastContextPercentage: args.inputTokens / 1000,
					lastInputTokens: args.inputTokens,
				});
				if (args.inFlightHistorian) {
					restoreInFlight =
						contextHandlerInternals.setInFlightHistorianForTests(
							args.sessionId,
							new Promise(() => undefined),
						);
				}

				messages = buildMessages();
				await handler({ messages }, contextFor(messages));

				const tags = getTagsBySession(db, args.sessionId);
				return {
					dropStatus: tags.find((tag) => tag.tagNumber === dropTag.tagNumber)
						?.status,
					readAStatus: tags.find((tag) => tag.messageId === "read-a")?.status,
					pendingOps: getPendingOps(db, args.sessionId).length,
				};
			} finally {
				restoreInFlight?.();
				clearContextHandlerSession(args.sessionId);
				closeQuietly(db);
			}
		}

		expect(
			await runScenario({
				sessionId: "ses-age-only-execute",
				inFlightHistorian: false,
				inputTokens: 75_020,
				queueDrop: false,
			}),
		).toEqual({ dropStatus: "active", readAStatus: "active", pendingOps: 0 });
		expect(
			await runScenario({
				sessionId: "ses-historian-veto-execute",
				inFlightHistorian: true,
				inputTokens: 70_000,
			}),
		).toEqual({
			dropStatus: "active",
			readAStatus: "active",
			pendingOps: 1,
		});
		expect(
			await runScenario({
				sessionId: "ses-historian-veto-force",
				inFlightHistorian: true,
				inputTokens: 85_000,
			}),
		).toMatchObject({
			dropStatus: "dropped",
			readAStatus: "dropped",
			pendingOps: 0,
		});
		expect(
			await runScenario({
				sessionId: "ses-historian-veto-none",
				inFlightHistorian: false,
				inputTokens: 70_000,
			}),
		).toMatchObject({
			dropStatus: "active",
			readAStatus: "active",
			pendingOps: 1,
		});
	});

	it("cleans stale ctx_reduce arcs across providers and replays already-stripped tags", async () => {
		const buildMessages = () =>
			[
				userMessage("older request", 1),
				{
					role: "assistant",
					content: [
						{ type: "text", text: "I will reduce now." },
						{
							type: "toolCall",
							id: "reduce-1",
							name: "ctx_reduce",
							arguments: {},
						},
					],
					timestamp: 2,
				},
				{
					...toolResultMessage("reduce-1", "reduced old tags", 3),
					toolName: "ctx_reduce",
				},
				userMessage("next request", 4),
				assistantMessage("newer answer", 5),
				userMessage("latest request", 6),
				assistantToolCall("reduce-2", "ctx_reduce", {}, 7),
				{
					...toolResultMessage("reduce-2", "reduced two", 8),
					toolName: "ctx_reduce",
				},
				assistantToolCall("reduce-3", "ctx_reduce", {}, 9),
				{
					...toolResultMessage("reduce-3", "reduced three", 10),
					toolName: "ctx_reduce",
				},
				assistantToolCall("reduce-4", "ctx_reduce", {}, 11),
				{
					...toolResultMessage("reduce-4", "reduced four", 12),
					toolName: "ctx_reduce",
				},
			] as never[];
		const entryIds = [
			"entry-1",
			"entry-reduce-owner",
			"entry-reduce-result",
			"entry-4",
			"entry-5",
			"entry-6",
			"entry-reduce-2-owner",
			"entry-reduce-2-result",
			"entry-reduce-3-owner",
			"entry-reduce-3-result",
			"entry-reduce-4-owner",
			"entry-reduce-4-result",
		];

		async function runProviderScenario(
			provider: string,
			replayProvider = provider,
		) {
			const db = createTestDb();
			try {
				const sessionId = `ses-stale-reduce-${provider}`;
				updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });
				const fake = createFakePi();
				registerPiContextHandler(fake.pi as never, {
					db,
					protectedTags: 2,
					heuristics: {},
					scheduler: { executeThresholdPercentage: 65 },
				});
				const handler = fake.handlers.get("context") as (
					event: { messages: never[] },
					ctx: never,
				) => Promise<{ messages: never[] }>;
				const contextFor = (
					messages: never[],
					tokens: number,
					providerForPass = provider,
				) =>
					({
						...fakeContext(sessionId, process.cwd(), entryIds, messages),
						model: {
							provider: providerForPass,
							id: "test-model",
							contextWindow: 100_000,
						},
						getContextUsage: () => ({
							tokens,
							percent: tokens / 1000,
							contextWindow: 100_000,
						}),
					}) as never;

				let messages = buildMessages();
				await handler({ messages }, contextFor(messages, 0));
				updateSessionMeta(db, sessionId, {
					lastResponseTime: Date.now(),
					cacheTtl: "59m",
					lastContextPercentage: 70,
					lastInputTokens: 70_000,
				});

				messages = buildMessages();
				signalPiPendingMaterialization(sessionId);
				await handler({ messages }, contextFor(messages, 70_000));
				const reduceStatus = getTagsBySession(db, sessionId).find(
					(tag) => tag.type === "tool" && tag.messageId === "reduce-1",
				)?.status;

				messages = buildMessages();
				const replay = await handler(
					{ messages },
					contextFor(messages, 1_000, replayProvider),
				);

				return {
					reduceStatus,
					replayedToolResult: replay.messages
						.filter(
							(m) =>
								m.role === "toolResult" &&
								(m as { toolCallId?: string }).toolCallId === "reduce-1",
						)
						.map((m) => textOf(m as never))
						.join(""),
				};
			} finally {
				clearContextHandlerSession(`ses-stale-reduce-${provider}`);
				closeQuietly(db);
			}
		}

		// Stale ctx_reduce cleanup removes call/result pairs or writes non-empty
		// markers; whether a provider accepts empty text must not restrict it.
		await expect(runProviderScenario("openai")).resolves.toEqual({
			reduceStatus: "dropped",
			replayedToolResult: "",
		});
		await expect(runProviderScenario("anthropic", "openai")).resolves.toEqual({
			reduceStatus: "dropped",
			replayedToolResult: "",
		});
	});

	it("latches one emergency batch per force-pressure episode and rearms only on safe edges", async () => {
		const db = createTestDb();
		const sessionId = "ses-forward-emergency-latch";
		const largeToolOutput = "word ".repeat(4999);
		try {
			updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				protectedTags: 0,
				heuristics: {},
				scheduler: { executeThresholdPercentage: 65 },
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			const buildMessages = () => {
				const messages = [userMessage("start tool burst", 1)];
				for (let i = 0; i < 40; i++) {
					messages.push(assistantToolCall(`call-${i}`, "bash", {}, 2 + i * 2), {
						...toolResultMessage(`call-${i}`, largeToolOutput, 3 + i * 2),
						toolName: "bash",
					});
				}
				messages.push(userMessage("continue", 50));
				return messages as never[];
			};
			const entryIds = Array.from(
				{ length: buildMessages().length },
				(_, index) => `entry-${index + 1}`,
			);
			const runPass = (tokens: number) => {
				const messages = buildMessages();
				return handler({ messages }, {
					...fakeContext(sessionId, process.cwd(), entryIds, messages),
					getContextUsage: () => ({
						tokens,
						percent: 10,
						contextWindow: 100_000,
					}),
				} as never);
			};
			const droppedToolCount = () =>
				getTagsBySession(db, sessionId).filter(
					(tag) => tag.type === "tool" && tag.status === "dropped",
				).length;

			await runPass(1_000);
			updateSessionMeta(db, sessionId, {
				lastResponseTime: Date.now(),
				cacheTtl: "59m",
				lastContextPercentage: 68,
				lastInputTokens: 68_000,
			});

			await runPass(85_000);
			const firstDropped = droppedToolCount();
			const toolCount = getTagsBySession(db, sessionId).filter(
				(tag) => tag.type === "tool",
			).length;
			expect(firstDropped).toBeGreaterThan(0);
			expect(firstDropped).toBeLessThan(toolCount);
			expect(getEmergencyInputSample(db, sessionId)).toBe(85_000);

			for (const percentage of [
				81.7246, 82.3389, 82.7754, 82.8856, 82.8856, 83.4737, 84.0778, 84.1683,
				84.6623, 85.1096, 83.8479, 84.2479, 84.4868, 84.7048, 85.185,
			]) {
				await runPass(Math.round(percentage * 1000));
				expect(getEmergencyInputSample(db, sessionId)).toBe(85_000);
				expect(droppedToolCount()).toBe(firstDropped);
			}

			await runPass(90_000);
			expect(droppedToolCount()).toBe(firstDropped);

			await runPass(70_000);
			expect(getEmergencyInputSample(db, sessionId)).toBe(0);
			await runPass(90_000);
			const afterPressureExit = droppedToolCount();
			expect(afterPressureExit).toBeGreaterThan(firstDropped);

			await runPass(92_000);
			expect(droppedToolCount()).toBe(afterPressureExit);
			const independentDrop = getTagsBySession(db, sessionId).find(
				(tag) => tag.type === "tool" && tag.status === "active",
			);
			if (!independentDrop)
				throw new Error("expected an active tool for the priced mutation");
			queuePendingOp(db, sessionId, independentDrop.tagNumber, "drop", 1);

			await runPass(93_000);
			expect(droppedToolCount()).toBe(afterPressureExit);
			expect(getPendingOps(db, sessionId)).toHaveLength(1);
			signalPiPendingMaterialization(sessionId);
			await runPass(93_000);
			expect(droppedToolCount()).toBeGreaterThan(afterPressureExit + 1);
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("does not replay persisted caveman compression when caveman is disabled", async () => {
		const db = createTestDb();
		const sessionId = "ses-pi-caveman-replay-disabled";
		const originalText =
			"The assistant should preserve the detailed explanation about queue scheduling because caveman replay is disabled.";
		try {
			updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				protectedTags: 0,
				heuristics: { caveman: { enabled: false, minChars: 1 } },
				scheduler: { executeThresholdPercentage: 65 },
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			const entryIds = ["entry-user", "entry-assistant"];
			const buildMessages = () =>
				[userMessage("start", 1), assistantMessage(originalText, 2)] as never[];
			const contextFor = (messages: never[]) =>
				({
					...fakeContext(sessionId, process.cwd(), entryIds, messages),
					getContextUsage: () => ({
						tokens: 1_000,
						percent: 1,
						contextWindow: 100_000,
					}),
				}) as never;

			let messages = buildMessages();
			await handler({ messages }, contextFor(messages));
			const assistantTag = getTagsBySession(db, sessionId)
				.filter((tag) => tag.type === "message")
				.sort((left, right) => right.tagNumber - left.tagNumber)[0];
			if (!assistantTag) throw new Error("expected assistant message tag");
			updateCavemanDepth(db, sessionId, assistantTag.tagNumber, 1);
			db.prepare(
				"INSERT OR REPLACE INTO source_contents (session_id, tag_id, content, created_at, harness) VALUES (?, ?, ?, ?, 'pi')",
			).run(sessionId, assistantTag.tagNumber, originalText, Date.now());

			messages = buildMessages();
			const result = await handler({ messages }, contextFor(messages));

			expect(textOf(result.messages[1] as never)).toContain(originalText);
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("keeps wire bytes stable on a forced pass with no emergency candidates", async () => {
		const db = createTestDb();
		const sessionId = "ses-forward-no-candidates";
		try {
			updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				protectedTags: 0,
				heuristics: {},
				scheduler: { executeThresholdPercentage: 65 },
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			const buildMessages = () =>
				[
					userMessage("stable user", 1),
					assistantMessage("stable answer", 2),
				] as never[];
			const entryIds = ["entry-1", "entry-2"];
			const runPass = async (tokens: number) => {
				const messages = buildMessages();
				return handler({ messages }, {
					...fakeContext(sessionId, process.cwd(), entryIds, messages),
					getContextUsage: () => ({
						tokens,
						percent: 10,
						contextWindow: 100_000,
					}),
				} as never);
			};
			const prime = await runPass(1_000);
			const stableWire = prime.messages.map((message) =>
				textOf(message as never),
			);
			updateSessionMeta(db, sessionId, {
				lastResponseTime: Date.now(),
				cacheTtl: "59m",
				lastContextPercentage: 68,
				lastInputTokens: 68_000,
			});

			const forced = await runPass(85_000);

			expect(
				forced.messages.map((message) => textOf(message as never)),
			).toEqual(stableWire);
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("shows the actionable emergency notification when Pi cannot abort the turn", async () => {
		const db = createTestDb();
		const sessionId = "ses-pi-emergency-notice";
		try {
			updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				scheduler: { executeThresholdPercentage: 65 },
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			const notify = mock(() => undefined);
			const messages = [userMessage("continue", 1)] as never[];
			await handler({ messages }, {
				...fakeContext(sessionId, process.cwd(), ["entry-1"], messages),
				ui: { notify },
				getContextUsage: () => ({
					tokens: 95_000,
					percent: 95,
					contextWindow: 100_000,
				}),
			} as never);

			expect(notify).toHaveBeenCalledWith(
				"Context full — /ctx-flush or /clear to continue.",
			);
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("handles a rejected asynchronous emergency notification", async () => {
		const db = createTestDb();
		const sessionId = "ses-pi-emergency-notice-reject";
		try {
			updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				scheduler: { executeThresholdPercentage: 65 },
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			const notify = mock(async () => {
				throw new Error("toast unavailable");
			});
			const messages = [userMessage("continue", 1)] as never[];

			await handler({ messages }, {
				...fakeContext(sessionId, process.cwd(), ["entry-1"], messages),
				ui: { notify },
				getContextUsage: () => ({
					tokens: 95_000,
					percent: 95,
					contextWindow: 100_000,
				}),
			} as never);
			await Promise.resolve();

			expect(notify).toHaveBeenCalledTimes(1);
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("disarms emergency recovery only after real pressure falls below the force threshold", async () => {
		async function runRecoveryPass(sessionId: string, tokens: number) {
			const db = createTestDb();
			try {
				updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });
				recordOverflowDetected(db, sessionId, undefined);
				const fake = createFakePi();
				registerPiContextHandler(fake.pi as never, {
					db,
					scheduler: { executeThresholdPercentage: 65 },
				});
				const handler = fake.handlers.get("context") as (
					event: { messages: never[] },
					ctx: never,
				) => Promise<{ messages: never[] }>;

				await handler({ messages: [] as never[] }, {
					...fakeContext(sessionId, process.cwd(), [], []),
					getContextUsage: () => ({
						tokens,
						percent: tokens / 1000,
						contextWindow: 100_000,
					}),
				} as never);

				return getOverflowState(db, sessionId).needsEmergencyRecovery;
			} finally {
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		}

		await expect(
			runRecoveryPass("ses-recovery-real-pressure-high", 85_000),
		).resolves.toBe(true);
		await expect(
			runRecoveryPass("ses-recovery-real-pressure-low", 10_000),
		).resolves.toBe(false);
	});

	for (const hasUI of [true, false])
		it(`uses live forward pressure when deciding whether to fire the historian (hasUI=${hasUI})`, async () => {
			const db = createTestDb();
			const sessionId = "ses-forward-historian-floor";
			try {
				updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });
				const runner = {
					harness: "pi",
					run: mock(async () => ({
						ok: true as const,
						assistantText:
							'<compartment start="1" end="2" title="Forward"><p1>Forward pressure history.</p1></compartment>',
						durationMs: 1,
					})),
				} as unknown as SubagentRunner;
				const fake = createFakePi();
				registerPiContextHandler(fake.pi as never, {
					db,
					protectedTags: 0,
					historian: {
						runner,
						model: "test/historian",
						historianChunkTokens: 20_000,
						executeThresholdPercentage: 80,
						protectedTags: 0,
					},
				});
				const handler = fake.handlers.get("context") as (
					event: { messages: never[] },
					ctx: never,
				) => Promise<{ messages: never[] }>;
				const prime = [userMessage("prime", 1)] as never[];
				await handler({ messages: prime }, {
					...fakeContext(sessionId, process.cwd(), ["entry-prime"], prime),
					getContextUsage: () => ({
						tokens: 1_000,
						percent: 1,
						contextWindow: 100_000,
					}),
				} as never);
				updateSessionMeta(db, sessionId, {
					lastResponseTime: Date.now(),
					cacheTtl: "59m",
					lastContextPercentage: 68,
					lastInputTokens: 68_000,
				});
				const messages = Array.from({ length: 12 }, (_, index) =>
					index % 2 === 0
						? userMessage(`user ${index}`, index + 2)
						: assistantMessage(`assistant ${index}`, index + 2),
				) as never[];
				await handler({ messages }, {
					...fakeContext(
						sessionId,
						process.cwd(),
						messages.map((_, index) => `entry-${index + 1}`),
						messages,
					),
					hasUI,
					getContextUsage: () => ({
						tokens: 85_000,
						percent: 10,
						contextWindow: 100_000,
					}),
				} as never);
				await awaitInFlightHistorians();

				expect(runner.run).toHaveBeenCalledTimes(1);
			} finally {
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});

	it("skips trigger-fired historian while /ctx-wrapup is active", async () => {
		const db = createTestDb();
		const sessionId = "ses-pi-wrapup-active-skip";
		try {
			acquireWrapupInProgress(db, sessionId, {
				holderId: "wrapup-holder",
				messagesToKeep: 20,
				anchorRawMessageCount: 100,
				targetEligibleEndOrdinal: 80,
				lastCompartmentEnd: 0,
				chunkIndex: 0,
				expectedChunks: 1,
			});
			const runner = {
				harness: "pi",
				run: mock(async () => ({
					ok: true as const,
					assistantText:
						'<compartment start="1" end="2" title="Skipped"><p1>Should not run.</p1></compartment>',
					durationMs: 1,
				})),
			} as unknown as SubagentRunner;
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				protectedTags: 0,
				historian: {
					runner,
					model: "test/historian",
					historianChunkTokens: 20_000,
					executeThresholdPercentage: 80,
					protectedTags: 0,
				},
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			const messages = Array.from({ length: 12 }, (_, index) =>
				index % 2 === 0
					? userMessage(`user ${index}`, index + 1)
					: assistantMessage(`assistant ${index}`, index + 1),
			) as never[];

			await handler({ messages }, {
				...fakeContext(
					sessionId,
					process.cwd(),
					messages.map((_, index) => `entry-${index + 1}`),
					messages,
				),
				getContextUsage: () => ({
					tokens: 85_000,
					percent: 85,
					contextWindow: 100_000,
				}),
			} as never);
			await awaitInFlightHistorians();

			const leaseRow = db
				.prepare(
					"SELECT holder_id AS holderId FROM compartment_state_lease WHERE session_id = ?",
				)
				.get(sessionId) as { holderId: string } | null;
			expect(leaseRow).toBeNull();
			expect(runner.run).not.toHaveBeenCalled();
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("fires trigger historian after an expired /ctx-wrapup marker", async () => {
		const db = createTestDb();
		const sessionId = "ses-pi-wrapup-expired-fire";
		try {
			acquireWrapupInProgress(
				db,
				sessionId,
				{
					holderId: "expired-wrapup-holder",
					messagesToKeep: 20,
					anchorRawMessageCount: 100,
					targetEligibleEndOrdinal: 80,
					lastCompartmentEnd: 0,
					chunkIndex: 0,
					expectedChunks: 1,
				},
				Date.now() - 10 * 60_000,
			);
			const runner = {
				harness: "pi",
				run: mock(async () => ({
					ok: true as const,
					assistantText:
						'<compartment start="1" end="2" title="Expired"><p1>Expired wrapup marker no longer blocks.</p1></compartment>',
					durationMs: 1,
				})),
			} as unknown as SubagentRunner;
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				protectedTags: 0,
				historian: {
					runner,
					model: "test/historian",
					historianChunkTokens: 20_000,
					executeThresholdPercentage: 80,
					protectedTags: 0,
				},
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			const messages = Array.from({ length: 12 }, (_, index) =>
				index % 2 === 0
					? userMessage(`user ${index}`, index + 1)
					: assistantMessage(`assistant ${index}`, index + 1),
			) as never[];

			await handler({ messages }, {
				...fakeContext(
					sessionId,
					process.cwd(),
					messages.map((_, index) => `entry-${index + 1}`),
					messages,
				),
				getContextUsage: () => ({
					tokens: 85_000,
					percent: 85,
					contextWindow: 100_000,
				}),
			} as never);
			await awaitInFlightHistorians();

			expect(runner.run).toHaveBeenCalledTimes(1);
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("derives historian triggerBudget from the same live-session inputs as OpenCode", () => {
		const db = createTestDb();
		try {
			const modelKey = "test/model";
			const contextLimit = 200_000;
			const executeThresholdPercentage = { default: 90, [modelKey]: 70 };
			const executeThresholdTokens = { [modelKey]: 80_000 };
			const opencodeThreshold = resolveExecuteThreshold(
				executeThresholdPercentage,
				modelKey,
				65,
				{
					tokensConfig: executeThresholdTokens,
					contextLimit,
					sessionId: "ses-parity-budget",
				},
			);
			const opencodeBudget = deriveTriggerBudget(
				contextLimit,
				opencodeThreshold,
			);

			const piInputs = resolvePiHistorianTriggerInputs({
				db,
				sessionId: "ses-parity-budget",
				modelKey: undefined,
				usageContextLimit: contextLimit,
				historian: {
					runner: {} as SubagentRunner,
					model: "test/historian",
					historianChunkTokens: 8000,
					executeThresholdPercentage,
					executeThresholdTokens: { default: 80_000 },
				},
			});

			expect(piInputs.executeThresholdPercentage).toBe(opencodeThreshold);
			expect(piInputs.triggerBudget).toBe(opencodeBudget);
		} finally {
			closeQuietly(db);
		}
	});

	it("resolves the full checkCompartmentTrigger argument set per evaluation", () => {
		const db = createTestDb();
		try {
			const historian = {
				runner: {} as SubagentRunner,
				model: "test/historian",
				historianChunkTokens: 8000,
				executeThresholdPercentage: 65,
				executeThresholdTokens: { default: 40_000 },
				commitClusterTrigger: { enabled: false, min_clusters: 9 },
				protectedTags: 3,
				keepReasoningTokens: 1100,
			};

			const small = resolvePiHistorianTriggerInputs({
				db,
				sessionId: "ses-full-fields",
				historian,
				modelKey: undefined,
				usageContextLimit: 100_000,
			});
			const large = resolvePiHistorianTriggerInputs({
				db,
				sessionId: "ses-full-fields",
				historian: { ...historian, executeThresholdTokens: undefined },
				modelKey: undefined,
				usageContextLimit: 1_000_000,
			});

			expect(small).toMatchObject({
				executeThresholdPercentage: 40,
				triggerBudget: 5000,
				protectedTags: 3,
				keepReasoningTokens: 1100,
				commitClusterTrigger: { enabled: false, min_clusters: 9 },
				// ceiling = contextLimit(100k) × execThreshold(40%) = 40000
				emergencyCeilingTokens: 40_000,
			});
			expect(large.triggerBudget).toBe(32_500);
		} finally {
			closeQuietly(db);
		}
	});

	it("matches OpenCode compartment trigger decisions for identical resolved inputs", () => {
		const db = createTestDb();
		const sessionId = "ses-trigger-parity";
		try {
			const rawMessages = Array.from({ length: 20 }, (_, index) => ({
				ordinal: index + 1,
				id: `msg-${index + 1}`,
				role: "user",
				// Exercise a proactive fire on text mass, not on message count.
				parts: [
					{
						type: "text",
						text: `meaningful turn ${index + 1}${" durable ledger".repeat(280)}`,
					},
				],
			}));
			for (let i = 1; i <= 20; i++) {
				insertTag(db, sessionId, `msg-${i}`, "message", 1000, i);
			}
			const usage = { percentage: 64, inputTokens: 64_000 };
			const contextLimit = 200_000;
			const executeThresholdPercentage = 65;
			const triggerBudget = deriveTriggerBudget(
				contextLimit,
				executeThresholdPercentage,
			);
			const historian = {
				runner: {} as SubagentRunner,
				model: "test/historian",
				historianChunkTokens: 8000,
				executeThresholdPercentage,
				commitClusterTrigger: { enabled: true, min_clusters: 3 },
				protectedTags: 20,
				keepReasoningTokens: 10000,
			};
			const piInputs = resolvePiHistorianTriggerInputs({
				db,
				sessionId,
				historian,
				modelKey: undefined,
				usageContextLimit: contextLimit,
			});

			withRawMessageProvider(
				sessionId,
				{ readMessages: () => rawMessages },
				() => {
					const sessionMeta = getOrCreateSessionMeta(db, sessionId);
					const opencodeDecision = checkCompartmentTrigger(
						db,
						sessionId,
						sessionMeta,
						usage,
						0,
						executeThresholdPercentage,
						triggerBudget,
						50,
						{ enabled: true, min_clusters: 3 },
					);
					const piDecision = checkCompartmentTrigger(
						db,
						sessionId,
						sessionMeta,
						usage,
						0,
						piInputs.executeThresholdPercentage,
						piInputs.triggerBudget,
						piInputs.keepReasoningTokens,
						piInputs.commitClusterTrigger,
					);

					const stripCreatedAtDeep = (value: unknown): unknown => {
						if (Array.isArray(value)) {
							return value.map(stripCreatedAtDeep);
						}
						if (!value || typeof value !== "object") return value;
						const entries = Object.entries(value as Record<string, unknown>)
							.filter(([key]) => key !== "createdAt")
							.map(([key, inner]) => [key, stripCreatedAtDeep(inner)]);
						return Object.fromEntries(entries);
					};

					expect(piInputs.triggerBudget).toBe(triggerBudget);
					expect(stripCreatedAtDeep(piDecision)).toEqual(
						stripCreatedAtDeep(opencodeDecision),
					);
					expect(piDecision).toMatchObject({
						shouldFire: true,
						reason: "projected_headroom",
					});
					for (let tag = 1; tag <= 15; tag++)
						queuePendingOp(db, sessionId, tag, "drop");
					const rideDecision = (
						explicitFlush: boolean,
						eligible?: ReadonlySet<number>,
					) =>
						checkCompartmentTrigger(
							db,
							sessionId,
							sessionMeta,
							{ percentage: 64, inputTokens: 64_000 },
							0,
							executeThresholdPercentage,
							triggerBudget,
							undefined,
							{ enabled: false, min_clusters: 3 },
							undefined,
							contextLimit,
							undefined,
							undefined,
							{ canClearReasoning: true },
							{
								hardFold: false,
								force: false,
								explicitFlush,
								publishedHistory: false,
							},
							eligible,
						);
					expect(rideDecision(false)).toMatchObject({
						shouldFire: true,
						reason: "projected_headroom",
					});
					// A ride permits an attempt, not a claim that the queued targets can change.
					expect(rideDecision(true)).toMatchObject({
						shouldFire: true,
						reason: "projected_headroom",
					});
					expect(rideDecision(true, new Set())).toMatchObject({
						shouldFire: true,
						reason: "projected_headroom",
					});
					expect(
						rideDecision(
							true,
							new Set(Array.from({ length: 15 }, (_, index) => index + 1)),
						),
					).toEqual({ shouldFire: false });
				},
			);
		} finally {
			closeQuietly(db);
		}
	});

	it("persists and clears top-level transform errors", async () => {
		const db = createTestDb();
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] } | undefined>;
			const throwingEvent = {} as { messages: never[] };
			Object.defineProperty(throwingEvent, "messages", {
				get: () => {
					throw new Error("boom messages");
				},
			});

			await expect(
				handler(throwingEvent, fakeContext("ses-context") as never),
			).rejects.toMatchObject({ name: "PiDegradedPassError" });
			// Refusal is immediate; storage diagnostics are deliberately deferred.
			await new Promise<void>((resolve) => setImmediate(resolve));
			expect(getOrCreateSessionMeta(db, "ses-context").lastTransformError).toBe(
				"boom messages",
			);

			await handler(
				{ messages: [userMessage("ok", 2)] as never[] },
				fakeContext("ses-context") as never,
			);
			expect(getOrCreateSessionMeta(db, "ses-context").lastTransformError).toBe(
				null,
			);
		} finally {
			closeQuietly(db);
		}
	});

	it("walks the Pi branch only once per context event with historian enabled", async () => {
		const db = createTestDb();
		try {
			const sessionId = "ses-pi-branch-once";
			clearContextHandlerSession(sessionId);
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				historian: {
					runner: {} as SubagentRunner,
					model: "test/historian",
					historianChunkTokens: 8000,
					executeThresholdPercentage: 65,
					triggerBudget: 8000,
				},
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			const messages = [userMessage("hello", 1), assistantMessage("answer", 2)];
			let getBranchCalls = 0;
			await handler({ messages: messages as never[] }, {
				...fakeContext(sessionId),
				sessionManager: {
					getSessionId: () => sessionId,
					getBranch: () => {
						getBranchCalls += 1;
						return messages.map((message, index) => ({
							type: "message",
							id: `entry-${index + 1}`,
							message,
						}));
					},
				},
				getContextUsage: () => ({
					tokens: 100,
					percent: 1,
					contextWindow: 100_000,
				}),
			} as never);

			expect(getBranchCalls).toBe(1);
		} finally {
			clearContextHandlerSession("ses-pi-branch-once");
			closeQuietly(db);
		}
	});

	it("serves injection drops and caveman compression identically on the next defer pass", async () => {
		const db = createTestDb();
		const sessionId = "ses-drop-caveman-same-pass";
		const gates: Array<{
			shouldRunHeuristics: boolean;
			shouldRunReasoningCleanup: boolean;
		}> = [];
		const restoreObserver =
			contextHandlerInternals.setMutationGateObserverForTests((snapshot) =>
				gates.push(snapshot),
			);
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				protectedTags: 0,
				heuristics: {
					caveman: { enabled: true, minChars: 20 },
					keepReasoningTokens: 0,
				},
				scheduler: { executeThresholdPercentage: 80 },
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] } | undefined>;
			const runPass = async (percent: number) => {
				const messages = [
					userMessage(
						"<system-reminder>\n[BACKGROUND BASH COMPLETED]\nThe task has been completed and the results are available.\n</system-reminder>",
						1,
					),
					assistantMessage(
						"The implementation has been completed <think>stale private thought</think> and the verification results are available for the reviewer.",
						2,
					),
					userMessage(
						"Continue with the implementation and review the results carefully.",
						3,
					),
					assistantMessage("latest answer", 4),
					userMessage("latest request", 5),
				];
				const result = await handler({ messages: messages as never[] }, {
					...fakeContext(
						sessionId,
						process.cwd(),
						messages.map((_, i) => `entry-${i}`),
						messages as never,
					),
					getContextUsage: () => ({
						tokens: percent * 1_000,
						percent,
						contextWindow: 100_000,
					}),
				} as never);
				if (!result) throw new Error("expected transformed messages");
				return result.messages;
			};
			const executed = await runPass(90);
			const tags = getTagsBySession(db, sessionId);
			expect(tags.some((tag) => tag.status === "dropped")).toBe(true);
			expect(
				tags.some((tag) => tag.status === "active" && tag.cavemanDepth > 0),
			).toBe(true);
			expect(
				getOrCreateSessionMeta(db, sessionId).clearedReasoningThroughTag,
			).toBeGreaterThan(0);
			expect(JSON.stringify(executed)).not.toContain("stale private thought");
			updateSessionMeta(db, sessionId, {
				lastResponseTime: Date.now(),
				cacheTtl: "59m",
				lastContextPercentage: 1,
				lastInputTokens: 1_000,
			});
			const deferred = await runPass(1);
			expect(gates.map((gate) => gate.shouldRunHeuristics)).toEqual([
				true,
				false,
			]);
			expect(gates.map((gate) => gate.shouldRunReasoningCleanup)).toEqual([
				true,
				false,
			]);
			expect(JSON.stringify(deferred)).toBe(JSON.stringify(executed));
			expect(JSON.stringify(executed)).not.toContain(
				"BACKGROUND BASH COMPLETED",
			);
		} finally {
			restoreObserver();
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("replays an inline-only watermark after restart without fresh age cleanup", async () => {
		const db = createTestDb();
		const sessionId = "ses-inline-reasoning-watermark";
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				heuristics: { keepReasoningTokens: 0 },
				scheduler: { executeThresholdPercentage: 80 },
			});
			let handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] } | undefined>;
			const runPass = async (percent: number, newUser = false) => {
				const messages = [
					userMessage("first", 1),
					assistantMessage(
						"Keep <think>stale private thought</think> visible",
						2,
					),
					userMessage("second", 3),
					assistantMessage("latest answer", 4),
				];
				const entryIds = [
					"entry-u1",
					"entry-inline",
					"entry-u2",
					"entry-latest",
				];
				if (newUser) {
					messages.push(userMessage("new request", 5));
					entryIds.push("entry-new");
				}
				const result = await handler({ messages: messages as never[] }, {
					...fakeContext(sessionId, process.cwd(), entryIds, messages as never),
					getContextUsage: () => ({
						tokens: percent * 1_000,
						percent,
						contextWindow: 100_000,
					}),
				} as never);
				if (!result) throw new Error("expected transformed messages");
				return result.messages;
			};

			const executed = await runPass(90);
			expect(textOf(executed[1])).toContain("Keep visible");
			expect(textOf(executed[1])).not.toContain("stale private thought");
			updateSessionMeta(db, sessionId, {
				lastResponseTime: Date.now(),
				cacheTtl: "59m",
				lastContextPercentage: 1,
				lastInputTokens: 1_000,
			});
			clearContextHandlerSession(sessionId);
			registerPiContextHandler(fake.pi as never, {
				db,
				heuristics: { keepReasoningTokens: 100000 },
				scheduler: { executeThresholdPercentage: 80 },
			});
			handler = fake.handlers.get("context") as typeof handler;
			const replayed = await runPass(1, true);
			expect(textOf(replayed[1])).toBe(textOf(executed[1]));
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("restores reasoning bytes when the durable watermark write fails", async () => {
		const db = createTestDb();
		const sessionId = "ses-reasoning-watermark-failure";
		let watermarkWriteAttempted = false;
		const restorePersistence =
			contextHandlerInternals.setReasoningWatermarkPersistenceForTests(() => {
				watermarkWriteAttempted = true;
				throw new Error("faulted reasoning watermark write");
			});
		try {
			updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				heuristics: { keepReasoningTokens: 0 },
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] } | undefined>;
			const buildPass = () => [
				userMessage("first", 1),
				{
					role: "assistant",
					timestamp: 2,
					providerPayload: {
						type: "openaiResponsesHistory",
						dt: true,
						items: [
							{
								type: "reasoning",
								encrypted_content: "durable native reasoning",
							},
						],
					},
					content: [
						{
							type: "thinking",
							thinking: "durable secret",
							thinkingSignature: "sig",
						},
						{ type: "text", text: "first answer" },
					],
				},
				userMessage("second", 3),
				assistantMessage("second answer", 4),
			];
			const runPass = async () => {
				const messages = buildPass();
				const result = await handler({ messages: messages as never[] }, {
					...fakeContext(
						sessionId,
						process.cwd(),
						["entry-u1", "entry-a1", "entry-u2", "entry-a2"],
						messages as never,
					),
					getContextUsage: () => ({
						tokens: 90_000,
						percent: 90,
						contextWindow: 100_000,
					}),
					model: {
						id: "test-codex",
						api: "openai-codex-responses",
						provider: "openai-codex",
						contextWindow: 100_000,
						compat: {
							requiresReasoningContentForAllAssistantTurns: false,
							requiresReasoningContentForToolCalls: false,
						},
					},
				} as never);
				if (!result) throw new Error("expected transformed messages");
				return result.messages;
			};

			const first = await runPass();
			const second = await runPass();
			expect(watermarkWriteAttempted).toBe(true);
			const firstThinking = (first[1] as { content: Record<string, unknown>[] })
				.content[0];
			expect(firstThinking).toMatchObject({
				thinking: "durable secret",
				thinkingSignature: "sig",
			});
			expect(first[1]).toMatchObject({
				providerPayload: {
					items: [
						{
							type: "reasoning",
							encrypted_content: "durable native reasoning",
						},
					],
				},
			});
			expect(JSON.stringify(second)).toBe(JSON.stringify(first));
			expect(
				getOrCreateSessionMeta(db, sessionId).clearedReasoningThroughTag,
			).toBe(0);
		} finally {
			restorePersistence();
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("retries a failed stable-id cutover, then executes and materializes exactly one successful new-scheme pass", async () => {
		const db = createTestDb();
		const sessionId = "ses-cutover-staged-stamp";
		const cutoverAttempts: boolean[] = [];
		const restoreHook =
			contextHandlerInternals.setAfterFallbackAdoptionForTests((isCutover) => {
				cutoverAttempts.push(isCutover);
				if (cutoverAttempts.length === 1) {
					throw new Error("fault after fallback adoption");
				}
			});
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				injection: { injectionBudgetTokens: 10_000 },
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] } | undefined>;
			const buildPass = () => [
				userMessage("hello", 1),
				assistantMessage("answer", 2),
			];
			const runPass = async () => {
				const messages = buildPass() as never[];
				return handler(
					{ messages },
					fakeContext(
						sessionId,
						process.cwd(),
						["entry-user", "entry-assistant"],
						messages,
					) as never,
				);
			};

			await expect(runPass()).rejects.toMatchObject({
				name: "PiDegradedPassError",
			});
			expect(getOrCreateSessionMeta(db, sessionId).piStableIdScheme ?? 0).toBe(
				0,
			);

			expect(await runPass()).toBeDefined();
			expect(
				getOrCreateSessionMeta(db, sessionId).cachedM0Bytes,
			).not.toBeNull();
			expect(getOrCreateSessionMeta(db, sessionId).piStableIdScheme).toBe(1);

			expect(await runPass()).toBeDefined();
			expect(cutoverAttempts).toEqual([true, true, false]);
			expect(getOrCreateSessionMeta(db, sessionId).piStableIdScheme).toBe(1);
		} finally {
			restoreHook();
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("fires a recovery historian on the first pass after persisted failure", async () => {
		const db = createTestDb();
		try {
			incrementHistorianFailure(db, "ses-context", "previous failure");
			const runner = {
				harness: "pi",
				run: mock(async () => ({
					ok: true as const,
					assistantText:
						'<compartment start="1" end="2" title="Recovered"><p1>Recovered prior Pi history.</p1></compartment>',
					durationMs: 1,
				})),
			} as unknown as SubagentRunner;
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				historian: {
					runner,
					model: "test/model",
					historianChunkTokens: 20_000,
				},
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			const messages = Array.from({ length: 12 }, (_, index) =>
				index % 2 === 0
					? userMessage(`user ${index}`, index + 1)
					: assistantMessage(`assistant ${index}`, index + 1),
			) as never[];
			const notify = mock(() => undefined);
			const ctx = {
				...fakeContext("ses-context"),
				ui: { notify },
				sessionManager: {
					getSessionId: () => "ses-context",
					getBranch: () =>
						messages.map((message, index) => ({
							type: "message",
							id: `entry-${index + 1}`,
							message,
						})),
				},
				getContextUsage: () => ({
					tokens: 100,
					percent: 10,
					contextWindow: 10_000,
				}),
			};

			await handler({ messages }, ctx as never);
			await new Promise((resolve) => setTimeout(resolve, 0));

			expect(runner.run).toHaveBeenCalledTimes(1);
			expect(notify).toHaveBeenCalledWith(
				expect.stringContaining("Historian recovery"),
			);
		} finally {
			closeQuietly(db);
		}
	});

	it("first pass after restart PRESERVES historian-failure + reasoning watermark while clearing usage", async () => {
		const db = createTestDb();
		try {
			const sessionId = "ses-firstpass-preserve";
			// Simulate pre-restart state: persisted pressure (so the reset block
			// fires), a persisted historian failure (restart recovery needs it),
			// and a reasoning watermark (clearing it would resurface reasoning).
			incrementHistorianFailure(db, sessionId, "previous failure");
			updateSessionMeta(db, sessionId, {
				lastContextPercentage: 62,
				lastInputTokens: 120_000,
				clearedReasoningThroughTag: 7,
			});
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			const msg = userMessage("after restart", 1);
			await handler({ messages: [msg] as never[] }, {
				...fakeContext(sessionId),
				sessionManager: { getSessionId: () => sessionId },
				// Same model as before (no model change) → first-pass path only.
				getContextUsage: () => ({
					tokens: 120_000,
					percent: 62,
					contextWindow: 200_000,
				}),
			} as never);

			const meta = getOrCreateSessionMeta(db, sessionId);
			// Usage fields cleared (stale pressure must not drive thresholds).
			expect(meta.lastContextPercentage).toBe(0);
			expect(meta.lastInputTokens).toBe(0);
			// PRESERVED — restart recovery + reasoning replay depend on these.
			expect(meta.clearedReasoningThroughTag).toBe(7);
			expect(
				getHistorianFailureState(db, sessionId).failureCount,
			).toBeGreaterThan(0);
		} finally {
			closeQuietly(db);
		}
	});

	it("keeps durable deferred publication signals when an in-flight historian publishes after session clear", async () => {
		const db = createTestDb();
		const sessionId = "ses-pi-cleared-historian-publish";
		let release!: () => void;
		let markStarted!: () => void;
		const started = new Promise<void>((resolve) => {
			markStarted = resolve;
		});
		try {
			incrementHistorianFailure(db, sessionId, "previous failure");
			const runner = {
				harness: "pi",
				run: mock(async () => {
					await new Promise<void>((resolve) => {
						release = resolve;
						markStarted();
					});
					return {
						ok: true as const,
						assistantText:
							'<compartment start="1" end="2" title="Cleared"><p1>Cleared session publication.</p1></compartment>',
						durationMs: 1,
					};
				}),
			} as unknown as SubagentRunner;
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				historian: {
					runner,
					model: "test/model",
					historianChunkTokens: 20_000,
				},
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			const messages = Array.from({ length: 12 }, (_, index) =>
				index % 2 === 0
					? userMessage(`user ${index}`, index + 1)
					: assistantMessage(`assistant ${index}`, index + 1),
			) as never[];

			await handler(
				{ messages },
				fakeContext(
					sessionId,
					process.cwd(),
					messages.map((_, index) => `entry-${index + 1}`),
					structuredClone(messages),
				) as never,
			);
			await started;
			expect(runner.run).toHaveBeenCalledTimes(1);

			clearContextHandlerSession(sessionId);
			await started;
			release();
			await awaitInFlightHistorians();

			expect(consumeDeferredHistoryRefresh(sessionId)).toBe(true);
			expect(consumeDeferredMaterialization(sessionId)).toBe(true);
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("keeps deferred publication signals when an in-flight historian publishes for an active session", async () => {
		const db = createTestDb();
		const sessionId = "ses-pi-active-historian-publish";
		let release!: () => void;
		let markStarted!: () => void;
		const started = new Promise<void>((resolve) => {
			markStarted = resolve;
		});
		try {
			incrementHistorianFailure(db, sessionId, "previous failure");
			const runner = {
				harness: "pi",
				run: mock(async () => {
					await new Promise<void>((resolve) => {
						release = resolve;
						markStarted();
					});
					return {
						ok: true as const,
						assistantText:
							'<compartment start="1" end="2" title="Active"><p1>Active session publication.</p1></compartment>',
						durationMs: 1,
					};
				}),
			} as unknown as SubagentRunner;
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				historian: {
					runner,
					model: "test/model",
					historianChunkTokens: 20_000,
				},
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			const messages = Array.from({ length: 12 }, (_, index) =>
				index % 2 === 0
					? userMessage(`user ${index}`, index + 1)
					: assistantMessage(`assistant ${index}`, index + 1),
			) as never[];

			await handler(
				{ messages },
				fakeContext(
					sessionId,
					process.cwd(),
					messages.map((_, index) => `entry-${index + 1}`),
					structuredClone(messages),
				) as never,
			);
			await started;
			release();
			await awaitInFlightHistorians();

			expect(consumeDeferredHistoryRefresh(sessionId)).toBe(true);
			expect(consumeDeferredMaterialization(sessionId)).toBe(true);
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	it("isolates deferred publication signals across multiple in-flight sessions when one is cleared", async () => {
		const db = createTestDb();
		const clearedSessionId = "ses-pi-cleared-multi-historian";
		const activeSessionId = "ses-pi-active-multi-historian";
		const releases: Array<() => void> = [];
		let markBothStarted!: () => void;
		const bothStarted = new Promise<void>((resolve) => {
			markBothStarted = resolve;
		});
		try {
			incrementHistorianFailure(db, clearedSessionId, "previous failure");
			incrementHistorianFailure(db, activeSessionId, "previous failure");
			const runner = {
				harness: "pi",
				run: mock(async () => {
					const callIndex = releases.length;
					await new Promise<void>((resolve) => {
						releases.push(resolve);
						if (releases.length === 2) markBothStarted();
					});
					return {
						ok: true as const,
						assistantText: `<compartment start="1" end="2" title="Multi ${callIndex}"><p1>Multi-session publication.</p1></compartment>`,
						durationMs: 1,
					};
				}),
			} as unknown as SubagentRunner;
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				historian: {
					runner,
					model: "test/model",
					historianChunkTokens: 20_000,
				},
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			const buildMessages = () =>
				Array.from({ length: 12 }, (_, index) =>
					index % 2 === 0
						? userMessage(`user ${index}`, index + 1)
						: assistantMessage(`assistant ${index}`, index + 1),
				) as never[];
			const clearedMessages = buildMessages();
			const activeMessages = buildMessages();

			await handler(
				{ messages: clearedMessages },
				fakeContext(
					clearedSessionId,
					process.cwd(),
					clearedMessages.map((_, index) => `cleared-entry-${index + 1}`),
					structuredClone(clearedMessages),
				) as never,
			);
			await handler(
				{ messages: activeMessages },
				fakeContext(
					activeSessionId,
					process.cwd(),
					activeMessages.map((_, index) => `active-entry-${index + 1}`),
					structuredClone(activeMessages),
				) as never,
			);
			await bothStarted;
			expect(runner.run).toHaveBeenCalledTimes(2);

			clearContextHandlerSession(clearedSessionId);
			for (const release of releases) release();
			await awaitInFlightHistorians();

			expect(consumeDeferredHistoryRefresh(clearedSessionId)).toBe(true);
			expect(consumeDeferredMaterialization(clearedSessionId)).toBe(true);
			expect(consumeDeferredHistoryRefresh(activeSessionId)).toBe(true);
			expect(consumeDeferredMaterialization(activeSessionId)).toBe(true);
		} finally {
			clearContextHandlerSession(clearedSessionId);
			clearContextHandlerSession(activeSessionId);
			closeQuietly(db);
		}
	});
	describe("executed m[0] hard-fold folds the execute pass in", () => {
		const BASE_MODEL = "anthropic/opus";
		const HARD_MODEL = "anthropic/sonnet";
		const BASE_SYSTEM_HASH = "sys-v1";
		const entryIds = ["entry-user", "entry-call", "entry-result"];

		const buildMessages = () =>
			[
				userMessage("start", 1),
				assistantToolCall("call-1", "bash", {}, 2),
				{
					...toolResultMessage("call-1", "x".repeat(4000), 3),
					toolName: "bash",
				},
			] as never[];

		function contextFor(sessionId: string, messages: never[]) {
			return {
				...fakeContext(sessionId, process.cwd(), entryIds, messages),
				getContextUsage: () => ({
					tokens: 4_000,
					percent: 4,
					contextWindow: 100_000,
				}),
			} as never;
		}

		async function primeBaseline(
			db: ReturnType<typeof createTestDb>,
			sessionId: string,
		) {
			updateSessionMeta(db, sessionId, {
				piStableIdScheme: 1,
				systemPromptHash: BASE_SYSTEM_HASH,
			});
			recordPiLiveModel(sessionId, BASE_MODEL);
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				protectedTags: 0,
				heuristics: {},
				injection: {
					injectionBudgetTokens: 10_000,
					muralEnabled: true,
				},
				scheduler: { executeThresholdPercentage: 80 },
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;

			const firstMessages = buildMessages();
			await handler(
				{ messages: firstMessages },
				contextFor(sessionId, firstMessages),
			);

			const toolTag = getTagsBySession(db, sessionId).find(
				(tag) => tag.type === "tool",
			);
			if (!toolTag) throw new Error("expected Pi tool tag after baseline pass");
			queuePendingOp(db, sessionId, toolTag.tagNumber, "drop", 1);
			updateSessionMeta(db, sessionId, {
				lastResponseTime: Date.now(),
				cacheTtl: "59m",
				lastContextPercentage: 40,
				lastInputTokens: 4_000,
			});

			return { handler, toolTagNumber: toolTag.tagNumber };
		}

		it("drains queued pending ops on a DEFER scheduler pass when m[0] HARD-folds", async () => {
			const db = createTestDb();
			const sessionId = "ses-pi-hardfold-drain";
			const gateSnapshots: Array<{
				foldDue: boolean;
				foldExecuted: boolean;
				shouldApplyPendingOps: boolean;
				shouldRunHeuristics: boolean;
				shouldRunReasoningCleanup: boolean;
			}> = [];
			const restoreObserver =
				contextHandlerInternals.setMutationGateObserverForTests((snapshot) => {
					gateSnapshots.push(snapshot);
				});
			try {
				const { handler, toolTagNumber } = await primeBaseline(db, sessionId);
				gateSnapshots.length = 0;
				recordPiLiveModel(sessionId, HARD_MODEL);

				const secondMessages = buildMessages();
				await handler(
					{ messages: secondMessages },
					contextFor(sessionId, secondMessages),
				);

				expect(gateSnapshots).toEqual([
					{
						foldDue: true,
						foldExecuted: true,
						foldBustsServedPrefix: true,
						shouldApplyPendingOps: true,
						shouldRunHeuristics: true,
						shouldRunReasoningCleanup: true,
					},
				]);
				expect(
					getTagsBySession(db, sessionId).find(
						(tag) => tag.tagNumber === toolTagNumber,
					)?.status,
				).toBe("dropped");
				expect(getPendingOps(db, sessionId)).toHaveLength(0);
			} finally {
				restoreObserver();
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});

		it("replays legacy marker skeletons on defer passes and converts them only on an executed HARD fold", async () => {
			const db = createTestDb();
			const sessionId = "ses-pi-legacy-skeleton";
			const largeContent = "L".repeat(2000);
			const ids = ["e-1", "e-2", "e-3", "e-4", "e-5", "e-6"];
			const build = () =>
				[
					userMessage("start", 1),
					assistantToolCall("call-small", "bash", { command: "ls -la" }, 2),
					{
						...toolResultMessage("call-small", "small output", 3),
						toolName: "bash",
					},
					assistantToolCall(
						"call-large",
						"write",
						{ filePath: "/tmp/a.txt", content: largeContent },
						4,
					),
					{
						...toolResultMessage("call-large", "wrote file", 5),
						toolName: "write",
					},
					userMessage("next prompt", 6),
				] as never[];
			try {
				updateSessionMeta(db, sessionId, {
					piStableIdScheme: 1,
					systemPromptHash: BASE_SYSTEM_HASH,
				});
				recordPiLiveModel(sessionId, BASE_MODEL);
				const fake = createFakePi();
				registerPiContextHandler(fake.pi as never, {
					db,
					protectedTags: 0,
					heuristics: {},
					injection: { injectionBudgetTokens: 10_000, muralEnabled: true },
					scheduler: { executeThresholdPercentage: 80 },
				});
				const handler = fake.handlers.get("context") as (
					event: { messages: never[] },
					ctx: never,
				) => Promise<{ messages: never[] }>;
				const pass = async () => {
					const messages = build();
					const out = await handler({ messages }, {
						...fakeContext(sessionId, process.cwd(), ids, messages),
						getContextUsage: () => ({
							tokens: 4_000,
							percent: 4,
							contextWindow: 100_000,
						}),
					} as never);
					return JSON.stringify(out.messages);
				};
				const modeOf = (tag: number) =>
					getTagsBySession(db, sessionId).find((t) => t.tagNumber === tag)
						?.dropMode;

				await pass();
				const toolTags = getTagsBySession(db, sessionId)
					.filter((tag) => tag.type === "tool")
					.sort((a, b) => a.tagNumber - b.tagNumber);
				expect(toolTags).toHaveLength(2);
				const [small, large] = toolTags.map((tag) => tag.tagNumber) as [
					number,
					number,
				];
				for (const tag of [small, large]) {
					updateTagStatus(db, sessionId, tag, "dropped");
					updateTagDropMode(db, sessionId, tag, "truncated");
				}
				updateSessionMeta(db, sessionId, {
					lastResponseTime: Date.now(),
					cacheTtl: "59m",
					lastContextPercentage: 40,
					lastInputTokens: 4_000,
				});

				// Defer passes replay the legacy marker byte-identically.
				const deferA = await pass();
				const deferB = await pass();
				expect(deferA).toContain(`{"dropped":"[dropped §${small}§]"}`);
				expect(deferA).toContain(`{"dropped":"[dropped §${large}§]"}`);
				expect(deferB).toBe(deferA);
				expect(modeOf(small)).toBe("truncated");

				// A HARD fold that re-renders m[0]/m[1] byte-identically (a stale
				// mutation cursor with no content change) keeps the cached prefix, so
				// it must not convert: the conversion would be the only byte change.
				db.prepare(
					"UPDATE session_meta SET cached_m0_max_mutation_id = 424242 WHERE session_id = ?",
				).run(sessionId);
				const identicalFold = await pass();
				expect(
					(
						db
							.prepare(
								"SELECT cached_m0_max_mutation_id AS id FROM session_meta WHERE session_id = ?",
							)
							.get(sessionId) as { id: number }
					).id,
				).not.toBe(424242);
				expect(identicalFold).toBe(deferA);
				expect(modeOf(small)).toBe("truncated");
				expect(modeOf(large)).toBe("truncated");

				// The executed HARD fold converts them to real-or-absent.
				recordPiLiveModel(sessionId, HARD_MODEL);
				const hard = await pass();
				expect(modeOf(small)).toBe("skeleton_real");
				expect(modeOf(large)).toBe("full");
				expect(hard).not.toContain('"dropped":');
				expect(hard).toContain('"arguments":{"command":"ls -la"}');
				expect(hard).toContain(`[dropped §${small}§]`);
				expect(hard).not.toContain("call-large");

				// The following defer pass replays the converted bytes identically.
				updateSessionMeta(db, sessionId, { lastResponseTime: Date.now() });
				expect(await pass()).toBe(hard);
			} finally {
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});

		it("holds queued pending ops when an executed HARD fold re-renders the served m[0]/m[1] byte-identically", async () => {
			// A structural mutation-log entry that changes no rendered content still
			// executes a HARD fold. The fold reproduces the served pair, so the
			// provider cache survives and a drain would be this pass's only bust.
			const db = createTestDb();
			const sessionId = "ses-pi-identical-hardfold-hold";
			const gateSnapshots: Array<Record<string, boolean>> = [];
			const restoreObserver =
				contextHandlerInternals.setMutationGateObserverForTests((snapshot) => {
					gateSnapshots.push(snapshot);
				});
			const sha = (messages: unknown) =>
				createHash("sha256").update(JSON.stringify(messages)).digest("hex");
			try {
				const { handler, toolTagNumber } = await primeBaseline(db, sessionId);
				const deferMessages = buildMessages();
				const defer = await handler(
					{ messages: deferMessages },
					contextFor(sessionId, deferMessages),
				);
				gateSnapshots.length = 0;

				queueM0Mutation(db, { sessionId, mutationType: "compartment_delete" });
				const hardMessages = buildMessages();
				const hard = await handler(
					{ messages: hardMessages },
					contextFor(sessionId, hardMessages),
				);

				expect(gateSnapshots).toEqual([
					{
						foldDue: true,
						foldExecuted: true,
						foldBustsServedPrefix: false,
						shouldApplyPendingOps: false,
						shouldRunHeuristics: false,
						shouldRunReasoningCleanup: false,
					},
				]);
				expect(
					getTagsBySession(db, sessionId).find(
						(tag) => tag.tagNumber === toolTagNumber,
					)?.status,
				).toBe("active");
				expect(getPendingOps(db, sessionId)).toHaveLength(1);
				expect(sha(hard.messages)).toBe(sha(defer.messages));

				// The next defer pass replays the same message bytes as the defer
				// pass before the fold.
				const afterMessages = buildMessages();
				const after = await handler(
					{ messages: afterMessages },
					contextFor(sessionId, afterMessages),
				);
				expect(sha(after.messages)).toBe(sha(defer.messages));
			} finally {
				restoreObserver();
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});

		it("Pi competing persisted pair cannot replace the pass-start prefix snapshot", async () => {
			const db = createTestDb();
			const sessionId = "ses-pi-competing-prefix";
			let restoreInjection = () => {};
			let restoreObserver = () => {};
			try {
				const { handler, toolTagNumber } = await primeBaseline(db, sessionId);
				const baselineMessages = buildMessages();
				const baseline = await handler(
					{ messages: baselineMessages },
					contextFor(sessionId, baselineMessages),
				);
				const pairA = JSON.stringify(baseline.messages);
				const gateSnapshots: Array<{
					foldDue: boolean;
					foldExecuted: boolean;
					shouldApplyPendingOps: boolean;
					shouldRunHeuristics: boolean;
					shouldRunReasoningCleanup: boolean;
				}> = [];
				restoreObserver =
					contextHandlerInternals.setMutationGateObserverForTests(
						(snapshot) => {
							gateSnapshots.push(snapshot);
						},
					);
				recordPiLiveModel(sessionId, HARD_MODEL);

				let competingWrites = 0;
				restoreInjection = contextHandlerInternals.setInjectM0M1PiForTests(
					(...args) => {
						if (args[2].length > 0) return injectM0M1Pi(...args);
						if (competingWrites === 0) {
							competingWrites += 1;
							db.prepare(
								`UPDATE session_meta
								    SET cached_m0_bytes = ?,
								        cached_m0_last_baseline_end_message_id = ?
								  WHERE session_id = ?`,
							).run(
								Buffer.from(
									"<session-history>PAIR_B</session-history>",
									"utf8",
								),
								"entry-user",
								sessionId,
							);
						}
						const exec = db.exec.bind(db);
						const blocker = spyOn(db, "exec").mockImplementation((sql) => {
							if (sql === "BEGIN IMMEDIATE")
								throw Object.assign(new Error("database is locked"), {
									code: "SQLITE_BUSY",
								});
							return exec(sql);
						});
						try {
							return injectM0M1Pi(...args);
						} finally {
							blocker.mockRestore();
						}
					},
				);

				const messages = buildMessages();
				const result = await handler(
					{ messages },
					contextFor(sessionId, messages),
				);

				expect(competingWrites).toBe(1);
				expect(JSON.stringify(result.messages)).toBe(pairA);
				expect(gateSnapshots).toEqual([
					{
						foldDue: true,
						foldExecuted: false,
						foldBustsServedPrefix: false,
						shouldApplyPendingOps: false,
						shouldRunHeuristics: false,
						shouldRunReasoningCleanup: false,
					},
				]);
				expect(getPendingOps(db, sessionId)).toHaveLength(1);
				expect(
					getTagsBySession(db, sessionId).find(
						(tag) => tag.tagNumber === toolTagNumber,
					)?.status,
				).toBe("active");
			} finally {
				restoreObserver();
				restoreInjection();
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});

		it("Pi contended prefix replays cached bytes then drains on the next persisted fold", async () => {
			const db = createTestDb();
			const sessionId = "ses-pi-persist-before-serve";
			let restoreInjection = () => {};
			try {
				const { handler, toolTagNumber } = await primeBaseline(db, sessionId);
				const raw = buildMessages();
				const baseline = await handler(
					{ messages: raw },
					contextFor(sessionId, raw),
				);
				const cachedBytes = JSON.stringify(baseline.messages.slice(0, 2));
				appendCompartments(db, sessionId, [
					{
						sequence: 1,
						startMessage: 1,
						endMessage: 1,
						startMessageId: "entry-user",
						endMessageId: "entry-user",
						title: "PUBLISHED_A",
						content: "PUBLISHED_A",
					},
				]);
				db.prepare(
					"UPDATE session_meta SET cached_m0_max_compartment_seq = NULL WHERE session_id = ?",
				).run(sessionId);
				let contend = true;
				restoreInjection = contextHandlerInternals.setInjectM0M1PiForTests(
					(...args) => {
						if (!contend || args[2].length > 0) return injectM0M1Pi(...args);
						const exec = db.exec.bind(db);
						const blocker = spyOn(db, "exec").mockImplementation((sql) => {
							if (sql === "BEGIN IMMEDIATE")
								throw Object.assign(new Error("database is locked"), {
									code: "SQLITE_BUSY",
								});
							return exec(sql);
						});
						try {
							return injectM0M1Pi(...args);
						} finally {
							blocker.mockRestore();
						}
					},
				);
				for (let pass = 0; pass < 3; pass++) {
					contend = pass < 2;
					const messages = buildMessages();
					const result = await handler(
						{ messages },
						contextFor(sessionId, messages),
					);
					if (contend) {
						expect(JSON.stringify(result.messages.slice(0, 2))).toBe(
							cachedBytes,
						);
						expect(getPendingOps(db, sessionId)).toHaveLength(1);
						expect(
							getTagsBySession(db, sessionId).find(
								(t) => t.tagNumber === toolTagNumber,
							)?.status,
						).toBe("active");
					} else {
						expect(JSON.stringify(result.messages.slice(0, 2))).toContain(
							"PUBLISHED_A",
						);
						expect(getPendingOps(db, sessionId)).toHaveLength(0);
						expect(
							getTagsBySession(db, sessionId).find(
								(t) => t.tagNumber === toolTagNumber,
							)?.status,
						).toBe("dropped");
					}
				}
			} finally {
				restoreInjection();
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});

		it.each([
			"first",
			"force",
			"force-soft",
		])("Pi %s-render recovery admits drops when contention requires fresh bytes", async (mode) => {
			const db = createTestDb();
			const sessionId = `ses-pi-fresh-${mode}`;
			let restoreInjection = () => {};
			try {
				if (mode === "force-soft")
					appendCompartments(db, sessionId, [
						{
							sequence: 1,
							startMessage: 1,
							endMessage: 1,
							startMessageId: "entry-user",
							endMessageId: "entry-user",
							title: "BASELINE",
							content: "BASELINE",
						},
					]);
				const { handler, toolTagNumber } = await primeBaseline(db, sessionId);
				appendCompartments(db, sessionId, [
					{
						sequence: mode === "force-soft" ? 2 : 1,
						startMessage: mode === "force-soft" ? 2 : 1,
						endMessage: mode === "force-soft" ? 2 : 1,
						startMessageId:
							mode === "force-soft" ? "new-covered" : "entry-user",
						endMessageId: mode === "force-soft" ? "new-covered" : "entry-user",
						title: "FRESH_RECOVERY",
						content: "FRESH_RECOVERY",
					},
				]);
				if (mode !== "force-soft")
					db.prepare(
						"UPDATE session_meta SET cached_m0_max_compartment_seq = NULL WHERE session_id = ?",
					).run(sessionId);
				if (mode === "first")
					db.prepare(
						"UPDATE session_meta SET cached_m0_bytes = NULL, cached_m1_bytes = NULL WHERE session_id = ?",
					).run(sessionId);
				let sawFallback = false;
				restoreInjection = contextHandlerInternals.setInjectM0M1PiForTests(
					(...args) => {
						if (mode === "force-soft" && args[2].length === 0)
							expect(
								mustMaterializePi(args[0], db, getCompartments(db, sessionId))
									.value,
							).toBe(false);
						const exec = db.exec.bind(db);
						const blocker = spyOn(db, "exec").mockImplementation((sql) => {
							if (sql === "BEGIN IMMEDIATE")
								throw Object.assign(new Error("database is locked"), {
									code: "SQLITE_BUSY",
								});
							return exec(sql);
						});
						try {
							const result = injectM0M1Pi(...args);
							sawFallback ||=
								result.contentionExhausted && !result.m0Materialized;
							return result;
						} finally {
							blocker.mockRestore();
						}
					},
				);
				const messages = buildMessages();
				const ctx = {
					...fakeContext(sessionId, process.cwd(), entryIds, messages),
					getContextUsage: () => ({
						tokens: mode.startsWith("force") ? 90000 : 4000,
						percent: mode.startsWith("force") ? 90 : 4,
						contextWindow: 100000,
					}),
				} as never;
				const result = await handler({ messages }, ctx);
				expect(sawFallback).toBe(true);
				expect(JSON.stringify(result.messages.slice(0, 2))).toContain(
					"FRESH_RECOVERY",
				);
				expect(getPendingOps(db, sessionId)).toHaveLength(0);
				expect(
					getTagsBySession(db, sessionId).find(
						(t) => t.tagNumber === toolTagNumber,
					)?.status,
				).toBe("dropped");
			} finally {
				restoreInjection();
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});

		it("keeps every mutation gate closed when a due fold is suppressed", async () => {
			const db = createTestDb();
			const sessionId = "ses-pi-hardfold-suppressed";
			const gateSnapshots: Array<{
				foldDue: boolean;
				foldExecuted: boolean;
				shouldApplyPendingOps: boolean;
				shouldRunHeuristics: boolean;
				shouldRunReasoningCleanup: boolean;
			}> = [];
			let restoreInjection = () => {};
			const restoreObserver =
				contextHandlerInternals.setMutationGateObserverForTests((snapshot) => {
					gateSnapshots.push(snapshot);
				});
			try {
				const { handler, toolTagNumber } = await primeBaseline(db, sessionId);
				gateSnapshots.length = 0;
				recordPiLiveModel(sessionId, HARD_MODEL);
				restoreInjection = contextHandlerInternals.setInjectM0M1PiForTests(
					() => ({
						injected: true,
						compartmentCount: 0,
						factCount: 0,
						memoryCount: 0,
						skippedVisibleMessages: 0,
						m0Materialized: false,
						m0Reason: "model_change",
						m0Bytes: 1,
						m1Bytes: 1,
						contentionExhausted: true,
						renderedBoundary: { endMessageId: null, ordinal: null },
						m1RenderedCoverage: null,
						syntheticLeadingCount: 0,
					}),
				);

				const secondMessages = buildMessages();
				await handler(
					{ messages: secondMessages },
					contextFor(sessionId, secondMessages),
				);

				expect(gateSnapshots).toEqual([
					{
						foldDue: true,
						foldExecuted: false,
						foldBustsServedPrefix: false,
						shouldApplyPendingOps: false,
						shouldRunHeuristics: false,
						shouldRunReasoningCleanup: false,
					},
				]);
				expect(
					getTagsBySession(db, sessionId).find(
						(tag) => tag.tagNumber === toolTagNumber,
					)?.status,
				).toBe("active");
				expect(getPendingOps(db, sessionId)).toHaveLength(1);
			} finally {
				restoreInjection();
				restoreObserver();
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});

		it("keeps queued drops gated when a mural-enabled HARD fold is only advisory", async () => {
			const db = createTestDb();
			const sessionId = "ses-pi-hardfold-nodrain";
			try {
				const { handler, toolTagNumber } = await primeBaseline(db, sessionId);

				const secondMessages = buildMessages();
				await handler(
					{ messages: secondMessages },
					contextFor(sessionId, secondMessages),
				);

				expect(
					getTagsBySession(db, sessionId).find(
						(tag) => tag.tagNumber === toolTagNumber,
					)?.status,
				).toBe("active");
				expect(getPendingOps(db, sessionId)).toHaveLength(1);
			} finally {
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});
	});

	describe("Pi wrapup then flush boundary adoption", () => {
		it("trims a first m[1] compartment on the busting pass and keeps the defer replay byte-identical", async () => {
			const db = createTestDb();
			const sessionId = "ses-pi-wrapup-flush-boundary";
			try {
				updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });
				const fake = createFakePi();
				registerPiContextHandler(fake.pi as never, {
					db,
					injection: { injectionBudgetTokens: 10_000 },
					scheduler: { executeThresholdPercentage: 80 },
				});
				const handler = fake.handlers.get("context") as (
					event: { messages: never[] },
					ctx: never,
				) => Promise<{ messages: never[] }>;
				const buildMessages = () =>
					[
						userMessage("covered request", 1),
						assistantMessage("covered answer", 2),
						userMessage("live tail", 3),
					] as never[];
				const runPass = async () => {
					const messages = buildMessages();
					return handler(
						{ messages },
						fakeContext(
							sessionId,
							process.cwd(),
							["entry-1", "entry-2", "entry-3"],
							messages,
						) as never,
					);
				};

				// Prime an empty m[0] baseline before wrapup publishes the first
				// compartment. Its max-compartment watermark is therefore -1.
				await runPass();
				appendCompartments(db, sessionId, [
					{
						sequence: 0,
						startMessage: 1,
						endMessage: 2,
						startMessageId: "entry-1",
						endMessageId: "entry-2",
						title: "Wrapped history",
						content: "U: covered request\nA: covered answer",
						p1: "U: covered request\nA: covered answer",
					},
				]);
				// /ctx-wrapup queues deferred publication signals; /ctx-flush upgrades
				// the next provider call to the priced busting/materializing pass.
				signalPiDeferredHistoryRefresh(sessionId);
				signalPiDeferredMaterialization(sessionId);
				signalPiHistoryRefresh(sessionId);
				signalPiPendingMaterialization(sessionId);

				const busting = await runPass();
				const deferred = await runPass();
				expect(JSON.stringify(deferred.messages)).toBe(
					JSON.stringify(busting.messages),
				);

				const bustingText = busting.messages.map((message) =>
					textOf(message as never),
				);
				expect(bustingText.join("\n")).toContain("Wrapped history");
				const rawTailText = bustingText.slice(2);
				expect(rawTailText).not.toContainEqual(
					expect.stringContaining("covered request"),
				);
				expect(rawTailText).not.toContainEqual(
					expect.stringContaining("covered answer"),
				);
				expect(rawTailText).toEqual([expect.stringContaining("live tail")]);
			} finally {
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});
	});

	describe("Pi deferred compaction marker drain", () => {
		it("strips an OMP extension summary only with matching Magic Context ownership", () => {
			const strip = contextHandlerInternals.stripMcOwnedPiCompactionSummary;
			for (const owner of ["fromHook", "fromExtension"]) {
				const messages = [
					{ role: "compactionSummary", summary: "marker", tokensBefore: 400 },
					userMessage("tail", 1),
				];
				const ids: (string | undefined)[] = [undefined, "kept"];
				expect(
					strip(messages as never[], ids, [
						{
							type: "compaction",
							summary: "marker",
							tokensBefore: 400,
							[owner]: true,
							details: { source: "magic-context" },
						},
					]),
				).toBe(true);
				expect(messages).toEqual([userMessage("tail", 1)]);
				expect(ids).toEqual(["kept"]);
			}
			for (const fields of [
				{ fromExtension: true, details: { source: "another-extension" } },
				{ fromExtension: true },
				{ details: { source: "magic-context" } },
				{
					fromExtension: true,
					details: { source: "magic-context" },
					summary: "different",
				},
			]) {
				const messages = [
					{ role: "compactionSummary", summary: "marker", tokensBefore: 400 },
				];
				expect(
					strip(
						messages as never[],
						[undefined],
						[
							{
								type: "compaction",
								summary: "marker",
								tokensBefore: 400,
								...fields,
							},
						],
					),
				).toBe(false);
				expect(messages).toHaveLength(1);
			}
		});

		function seedCompartment(
			db: ReturnType<typeof createTestDb>,
			sessionId: string,
		): void {
			appendCompartments(db, sessionId, [
				{
					sequence: 0,
					startMessage: 1,
					endMessage: 2,
					startMessageId: "entry-1",
					endMessageId: "entry-2",
					title: "Compacted",
					content: "Older history.",
				},
			]);
		}

		async function runDrainPass(args: {
			db: ReturnType<typeof createTestDb>;
			sessionId: string;
			appendCompaction?: (...args: unknown[]) => string | undefined;
			appendedEntryFields?: Record<string, unknown>;
			messages?: unknown[];
			entryIds?: string[];
			branchAvailable?: boolean;
			omitAppendedCompactionEntry?: boolean;
			contextPercent?: number;
		}): Promise<void> {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db: args.db,
				injection: { injectionBudgetTokens: 10_000 },
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			const messages = (args.messages ?? [
				userMessage("first", 1),
				assistantMessage("second", 2),
				userMessage("third", 3),
			]) as never[];
			const ctx = fakeContext(
				args.sessionId,
				process.cwd(),
				args.entryIds ?? ["entry-1", "entry-2", "entry-3"],
				messages as never,
			) as never as {
				sessionManager: {
					getBranch: () => unknown[];
					getEntry?: (id: string) => unknown;
					appendCompaction?: (...args: unknown[]) => string | undefined;
				};
			};
			const branchEntries =
				args.branchAvailable === false ? [] : ctx.sessionManager.getBranch();
			if (args.branchAvailable === false) {
				delete (ctx.sessionManager as { getBranch?: () => unknown[] })
					.getBranch;
			} else {
				ctx.sessionManager.getBranch = () => branchEntries;
			}
			if (args.appendCompaction) {
				ctx.sessionManager.getEntry = (id) =>
					branchEntries.find((entry) => (entry as { id?: string }).id === id);
				ctx.sessionManager.appendCompaction = (
					summary,
					firstKeptEntryId,
					tokensBefore,
					details,
					fromHook,
					_usage,
				) => {
					const compactionId = args.appendCompaction?.(
						summary,
						firstKeptEntryId,
						tokensBefore,
						details,
						fromHook,
					);
					if (
						typeof compactionId === "string" &&
						!args.omitAppendedCompactionEntry
					) {
						branchEntries.push({
							type: "compaction",
							id: compactionId,
							firstKeptEntryId,
							details,
							...args.appendedEntryFields,
						});
					}
					return compactionId;
				};
			}
			if (args.contextPercent !== undefined) {
				(ctx as { getContextUsage: () => unknown }).getContextUsage = () => ({
					tokens: args.contextPercent === 0 ? 0 : 90_000,
					percent: args.contextPercent,
					contextWindow: 100_000,
				});
			}
			await handler({ messages }, ctx as never);
		}

		it("keeps the turn's prompt for a summary ending inside a turn instead of retiring the marker", async () => {
			const db = createTestDb();
			const sessionId = "ses-pi-marker-synthetic-kept";
			const logger = await import("@magic-context/core/shared/logger");
			const log = spyOn(logger, "sessionLog");
			try {
				seedCompartment(db, sessionId);
				setPendingPiCompactionMarkerState(db, sessionId, {
					firstKeptEntryId: null,
					endMessageId: "entry-2",
					ordinal: 2,
					tokensBefore: 2151,
					summary: "Mock history",
					publishedAt: 1,
				});
				signalPiDeferredHistoryRefresh(sessionId);
				signalPiPendingMaterialization(sessionId);
				const appendCompaction = mock(() => "compact-1");
				const args = {
					db,
					sessionId,
					appendCompaction,
					messages: [
						userMessage("first", 1),
						assistantMessage("second", 2),
						toolResultMessage("call", "result", 3),
						assistantMessage("fourth", 4),
					],
					entryIds: ["entry-1", "entry-2", "result-3", "entry-4"],
				};
				await runDrainPass(args);
				expect(getPendingPiCompactionMarkerState(db, sessionId)).toBeNull();
				await runDrainPass(args);
				// The summary ends on "second"; a tool result and the reply "fourth"
				// follow, so the turn prompted by "first" goes on and the request's
				// history cut keeps that prompt. The marker keeps it as well.
				expect(appendCompaction).toHaveBeenCalledTimes(1);
				expect(appendCompaction.mock.calls[0]?.[1]).toBe("entry-1");
				const clears = log.mock.calls.filter(
					([id, text]) =>
						id === sessionId && text.startsWith("Pi compaction-marker clear:"),
				);
				expect(clears).toHaveLength(1);
				expect(clears[0]?.[1]).toContain("reason=applied");
			} finally {
				log.mockRestore();
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});

		it("drains a deferred Pi marker only on a materializing pass", async () => {
			const db = createTestDb();
			const sessionId = "ses-pi-marker-drain";
			try {
				seedCompartment(db, sessionId);
				setPendingPiCompactionMarkerState(db, sessionId, {
					firstKeptEntryId: "entry-3",
					endMessageId: "entry-2",
					ordinal: 2,
					tokensBefore: 10,
					summary: "summary",
					publishedAt: 1,
				});
				signalPiDeferredHistoryRefresh(sessionId);
				signalPiPendingMaterialization(sessionId);
				const appendCompaction = mock(() => "compact-1");

				await runDrainPass({ db, sessionId, appendCompaction });

				expect(appendCompaction).toHaveBeenCalledTimes(1);
				expect(getPendingPiCompactionMarkerState(db, sessionId)).toBeNull();
				expect(consumeDeferredHistoryRefresh(sessionId)).toBe(false);
			} finally {
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});

		it("re-derives an unresolved kept entry on the next materializing pass", async () => {
			const db = createTestDb();
			const sessionId = "ses-pi-marker-rederive";
			try {
				seedCompartment(db, sessionId);
				setPendingPiCompactionMarkerState(db, sessionId, {
					firstKeptEntryId: null,
					endMessageId: "entry-2",
					ordinal: 2,
					tokensBefore: 10,
					summary: "summary",
					publishedAt: 1,
				});
				signalPiDeferredHistoryRefresh(sessionId);
				signalPiDeferredMaterialization(sessionId);
				signalPiPendingMaterialization(sessionId);
				const appendCompaction = mock(() => "compact-rederived");

				await runDrainPass({ db, sessionId, appendCompaction });

				expect(appendCompaction).toHaveBeenCalledWith(
					"summary",
					"entry-3",
					10,
					expect.objectContaining({ lastCompactedOrdinal: 2 }),
					true,
				);
				expect(getPendingPiCompactionMarkerState(db, sessionId)).toBeNull();
			} finally {
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});

		it("preserves deferred marker signals on contention fallback, then drains after a covered render", async () => {
			const db = createTestDb();
			const sessionId = "ses-pi-marker-contention-retry";
			const appendCompaction = mock(() => "compact-1");
			let contention = true;
			const restoreInjection = contextHandlerInternals.setInjectM0M1PiForTests(
				(_state, _db, _messages) => ({
					injected: true,
					compartmentCount: 1,
					factCount: 0,
					memoryCount: 0,
					skippedVisibleMessages: 0,
					m0Materialized: !contention,
					m0Reason: contention ? "contention" : "test_success",
					m0Bytes: 2,
					m1Bytes: 2,
					contentionExhausted: contention,
					renderedBoundary: contention
						? { endMessageId: "entry-1", ordinal: 1 }
						: { endMessageId: "entry-2", ordinal: 2 },
					m1RenderedCoverage: null,
					syntheticLeadingCount: 0,
				}),
			);
			try {
				seedCompartment(db, sessionId);
				setPendingPiCompactionMarkerState(db, sessionId, {
					firstKeptEntryId: "entry-3",
					endMessageId: "entry-2",
					ordinal: 2,
					tokensBefore: 10,
					summary: "summary",
					publishedAt: 1,
				});
				signalPiDeferredHistoryRefresh(sessionId);
				signalPiDeferredMaterialization(sessionId);

				await runDrainPass({
					db,
					sessionId,
					appendCompaction,
					contextPercent: 90,
				});

				expect(appendCompaction).not.toHaveBeenCalled();
				expect(getPendingPiCompactionMarkerState(db, sessionId)).not.toBeNull();
				expect(consumeDeferredHistoryRefresh(sessionId)).toBe(true);
				expect(consumeDeferredMaterialization(sessionId)).toBe(true);
				signalPiDeferredHistoryRefresh(sessionId);
				signalPiDeferredMaterialization(sessionId);

				contention = false;
				await runDrainPass({
					db,
					sessionId,
					appendCompaction,
					contextPercent: 90,
				});

				expect(appendCompaction).toHaveBeenCalledTimes(1);
				expect(getPendingPiCompactionMarkerState(db, sessionId)).toBeNull();
				expect(consumeDeferredHistoryRefresh(sessionId)).toBe(false);
				expect(consumeDeferredMaterialization(sessionId)).toBe(false);
			} finally {
				restoreInjection();
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});

		it("defers rehydrated Pi marker signals until the next natural bust", async () => {
			const db = createTestDb();
			const sessionId = "ses-pi-marker-rehydrated-deferred";
			const logger = await import("@magic-context/core/shared/logger");
			const log = spyOn(logger, "sessionLog");
			try {
				const { signalPiDeferredCompactionMarkerDrain } = await import(
					"./index"
				);
				seedCompartment(db, sessionId);
				const appendCompaction = mock(() => "compact-1");

				await runDrainPass({ db, sessionId, appendCompaction });

				setPendingPiCompactionMarkerState(db, sessionId, {
					firstKeptEntryId: "entry-3",
					endMessageId: "entry-2",
					ordinal: 2,
					tokensBefore: 10,
					summary: "summary",
					publishedAt: 1,
				});
				signalPiDeferredCompactionMarkerDrain(sessionId);
				expect(hasPendingMaterialization(sessionId)).toBe(false);

				await runDrainPass({
					db,
					sessionId,
					appendCompaction,
					contextPercent: 0,
				});

				expect(appendCompaction).not.toHaveBeenCalled();
				expect(getPendingPiCompactionMarkerState(db, sessionId)).not.toBeNull();
				await runDrainPass({
					db,
					sessionId,
					appendCompaction,
					contextPercent: 0,
				});
				expect(
					log.mock.calls.filter(
						([id, text]) =>
							id === sessionId && text.includes("gate=drain-not-eligible"),
					),
				).toHaveLength(1);

				await runDrainPass({
					db,
					sessionId,
					appendCompaction,
					contextPercent: 90,
				});

				expect(appendCompaction).toHaveBeenCalledTimes(1);
				expect(getPendingPiCompactionMarkerState(db, sessionId)).toBeNull();
				expect(consumePendingMaterialization(sessionId)).toBe(false);
			} finally {
				log.mockRestore();
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});

		it("drains the published Pi marker at ordinal 9 with floor 10 on the first bust after low-usage defers", async () => {
			const db = createTestDb();
			const sessionId = "ses-pi-marker-9-floor-10";
			const fake = createFakePi();
			const logger = await import("@magic-context/core/shared/logger");
			const logCalls = spyOn(logger, "sessionLog");
			const pending = {
				endMessageId: "synth-user-38b47eef",
				firstKeptEntryId: "5fedebb3",
				ordinal: 9,
				publishedAt: 1791428662185,
				summary:
					"Magic Context compacted: Corrected noisy Tier 0 detectors, validated historical recall, ran canary orders 0-19",
				tokensBefore: 1186,
			};
			const appendCompaction = mock((..._args: unknown[]) => "compact-9");
			try {
				updateSessionMeta(db, sessionId, {
					piStableIdScheme: 1,
					lastResponseTime: Date.now(),
				});
				registerPiContextHandler(fake.pi as never, {
					db,
					injection: { injectionBudgetTokens: 10_000 },
					scheduler: { executeThresholdPercentage: 80 },
				});
				const handler = fake.handlers.get("context") as (
					event: { messages: never[] },
					ctx: never,
				) => Promise<{ messages: never[] }>;
				const pass = async (percent: number) => {
					const messages = Array.from({ length: 11 }, (_, index) =>
						index % 2 === 0
							? userMessage(`request ${index + 1}`, index + 1)
							: assistantMessage(`answer ${index + 1}`, index + 1),
					);
					const entryIds = messages.map((_, index) =>
						index === 8
							? pending.endMessageId
							: index === 9
								? pending.firstKeptEntryId
								: `entry-${index + 1}`,
					);
					const ctx = fakeContext(sessionId, process.cwd(), entryIds, messages);
					const branchEntries: unknown[] = ctx.sessionManager.getBranch();
					return handler({ messages: messages as never[] }, {
						...ctx,
						getContextUsage: () => ({
							tokens: percent * 1000,
							percent,
							contextWindow: 100_000,
						}),
						sessionManager: {
							...ctx.sessionManager,
							getBranch: () => branchEntries,
							getEntry: (id: string) =>
								branchEntries.find(
									(entry) => (entry as { id?: string }).id === id,
								),
							appendCompaction: (
								summary: unknown,
								firstKeptEntryId: unknown,
								tokensBefore: unknown,
								details: unknown,
								fromHook: unknown,
								_usage: unknown,
							) => {
								const id = appendCompaction(
									summary,
									firstKeptEntryId,
									tokensBefore,
									details,
									fromHook,
								);
								branchEntries.push({
									type: "compaction",
									id,
									firstKeptEntryId,
									details,
								});
								return id;
							},
						},
					} as never);
				};
				const decision = () =>
					logCalls.mock.calls
						.filter(
							([id, message]) =>
								id === sessionId && message.startsWith("transform:"),
						)
						.at(-1)?.[1];

				// Warm an existing history baseline, as in a session that has already
				// compacted ordinals 1-4, so first publication is not a HARD-fold trigger.
				appendCompartments(db, sessionId, [
					{
						sequence: 0,
						startMessage: 1,
						endMessage: 4,
						startMessageId: "entry-1",
						endMessageId: "entry-4",
						title: "Earlier history",
						content: "Previously compacted requests and answers.",
					},
				]);
				const baseline = await pass(1);
				appendCompartments(db, sessionId, [
					{
						sequence: 1,
						startMessage: 5,
						endMessage: 7,
						startMessageId: "entry-5",
						endMessageId: "entry-7",
						title: "Detector corrections",
						content: "Corrected noisy Tier 0 detectors.",
					},
					{
						sequence: 2,
						startMessage: 7,
						endMessage: 9,
						startMessageId: "entry-7",
						endMessageId: pending.endMessageId,
						title: "Recall validation",
						content: "Validated historical recall, ran canary orders 0-19.",
					},
				]);
				// Publication advances the protected-tail floor to the FIRST kept
				// ordinal, while the pending marker names the LAST summarized one.
				recordProtectedTailPublicationFloor(db, sessionId, 10);
				setPendingPiCompactionMarkerState(db, sessionId, pending);
				signalPiDeferredHistoryRefresh(sessionId);
				signalPiDeferredMaterialization(sessionId);
				expect(hasPendingMaterialization(sessionId)).toBe(false);
				for (const percent of [1, 9.555953650947497, 15]) {
					expect((await pass(percent)).messages).toEqual(baseline.messages);
					expect(decision()).toContain("decision=defer");
					expect(appendCompaction).not.toHaveBeenCalled();
					expect(getPendingPiCompactionMarkerState(db, sessionId)).toEqual(
						pending,
					);
					expect(
						getOrCreateSessionMeta(db, sessionId).priorBoundaryOrdinal,
					).toBe(10);
				}

				// Cross the execute threshold without entering the force band or
				// sending explicit flush signals. No further publication is needed.
				const busting = await pass(81);
				expect(decision()).toContain("decision=execute");
				expect(busting.messages.map(textOf).join("\n")).toContain(
					"Recall validation",
				);
				expect(appendCompaction).toHaveBeenCalledTimes(1);
				expect(appendCompaction).toHaveBeenCalledWith(
					pending.summary,
					"5fedebb3",
					1186,
					{ source: "magic-context", lastCompactedOrdinal: 9 },
					true,
				);
				expect(getPendingPiCompactionMarkerState(db, sessionId)).toBeNull();
				expect(consumeDeferredHistoryRefresh(sessionId)).toBe(false);
				expect(consumeDeferredMaterialization(sessionId)).toBe(false);
			} finally {
				logCalls.mockRestore();
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});

		it("retries the durable marker after serving and consuming publication flags", async () => {
			const db = createTestDb();
			const sessionId = "ses-pi-marker-independent-retry";
			let unavailable = true;
			const appendCompaction = mock(() =>
				unavailable ? undefined : "compact-retry",
			);
			try {
				seedCompartment(db, sessionId);
				setPendingPiCompactionMarkerState(db, sessionId, {
					firstKeptEntryId: "entry-3",
					endMessageId: "entry-2",
					ordinal: 2,
					tokensBefore: 10,
					summary: "summary",
					publishedAt: 1,
				});
				signalPiDeferredHistoryRefresh(sessionId);
				signalPiDeferredMaterialization(sessionId);
				await runDrainPass({
					db,
					sessionId,
					appendCompaction,
					contextPercent: 70,
				});
				expect(appendCompaction).toHaveBeenCalledTimes(1);
				expect(getPendingPiCompactionMarkerState(db, sessionId)).not.toBeNull();
				expect(consumeDeferredHistoryRefresh(sessionId)).toBe(false);
				expect(consumeDeferredMaterialization(sessionId)).toBe(false);
				unavailable = false;
				await runDrainPass({
					db,
					sessionId,
					appendCompaction,
					contextPercent: 70,
				});
				expect(appendCompaction).toHaveBeenCalledTimes(2);
				expect(getPendingPiCompactionMarkerState(db, sessionId)).toBeNull();
			} finally {
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});

		it("preserves blob_Y independently of served publication bookkeeping when CAS clear loses", async () => {
			const db = createTestDb();
			const sessionId = "ses-pi-marker-cas-loss";
			const blobY = {
				firstKeptEntryId: "entry-3",
				endMessageId: "entry-2",
				ordinal: 2,
				tokensBefore: 20,
				summary: "newer",
				publishedAt: 2,
			};
			try {
				seedCompartment(db, sessionId);
				setPendingPiCompactionMarkerState(db, sessionId, {
					firstKeptEntryId: "entry-3",
					endMessageId: "entry-2",
					ordinal: 2,
					tokensBefore: 10,
					summary: "older",
					publishedAt: 1,
				});
				signalPiDeferredHistoryRefresh(sessionId);
				signalPiPendingMaterialization(sessionId);
				const appendCompaction = mock(() => {
					setPendingPiCompactionMarkerState(db, sessionId, blobY);
					return "compact-1";
				});

				await runDrainPass({ db, sessionId, appendCompaction });

				expect(getPendingPiCompactionMarkerState(db, sessionId)).toEqual(blobY);
				expect(consumeDeferredHistoryRefresh(sessionId)).toBe(false);
			} finally {
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});

		it("drains a manually seeded blob on an explicit flush/materialization pass", async () => {
			const db = createTestDb();
			const sessionId = "ses-pi-marker-flush-no-drain";
			const blob = {
				firstKeptEntryId: "entry-3",
				endMessageId: "entry-2",
				ordinal: 2,
				tokensBefore: 10,
				summary: "summary",
				publishedAt: 1,
			};
			try {
				seedCompartment(db, sessionId);
				setPendingPiCompactionMarkerState(db, sessionId, blob);
				signalPiHistoryRefresh(sessionId);
				signalPiPendingMaterialization(sessionId);
				const appendCompaction = mock(() => "compact-1");

				await runDrainPass({ db, sessionId, appendCompaction });

				expect(appendCompaction).toHaveBeenCalledTimes(1);
				expect(getPendingPiCompactionMarkerState(db, sessionId)).toBeNull();
			} finally {
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});

		it("drains on m[1]-only coverage: fresh publication, no HARD fold", async () => {
			const db = createTestDb();
			const sessionId = "ses-pi-marker-m1-coverage";
			const appendCompaction = mock(() => "compact-1");
			// The exact shape a normal publication produces: m[0] still carries
			// the empty pre-publication baseline (renderedBoundary <none> — no
			// HARD fold has moved the compartment into m[0]), while the new
			// compartment rendered into THIS pass's m[1] delta covers the marker.
			const restoreInjection = contextHandlerInternals.setInjectM0M1PiForTests(
				(_state, _db, _messages) => ({
					injected: true,
					compartmentCount: 1,
					factCount: 0,
					memoryCount: 0,
					skippedVisibleMessages: 0,
					m0Materialized: false,
					m0Reason: null,
					m0Bytes: 35,
					m1Bytes: 518,
					contentionExhausted: false,
					renderedBoundary: { endMessageId: null, ordinal: null },
					m1RenderedCoverage: { endMessageId: "entry-2", ordinal: 2 },
					syntheticLeadingCount: 0,
				}),
			);
			try {
				seedCompartment(db, sessionId);
				setPendingPiCompactionMarkerState(db, sessionId, {
					firstKeptEntryId: "entry-3",
					endMessageId: "entry-2",
					ordinal: 2,
					tokensBefore: 10,
					summary: "summary",
					publishedAt: 1,
				});
				signalPiDeferredHistoryRefresh(sessionId);
				signalPiPendingMaterialization(sessionId);

				await runDrainPass({
					db,
					sessionId,
					appendCompaction,
					contextPercent: 90,
				});

				expect(appendCompaction).toHaveBeenCalledTimes(1);
				expect(getPendingPiCompactionMarkerState(db, sessionId)).toBeNull();
				expect(consumeDeferredHistoryRefresh(sessionId)).toBe(false);
			} finally {
				restoreInjection();
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});

		it("preserves the marker when a sibling-fallback serves stale m[1] (null coverage)", async () => {
			const db = createTestDb();
			const sessionId = "ses-pi-marker-sibling-fallback";
			const appendCompaction = mock(() => "compact-1");
			// softRefreshCachedM1Pi's sibling-fallback serves a sibling's stale
			// cached m[1] with recomputed=false while contentionExhausted stays
			// FALSE — the contention veto alone does not catch it, so the
			// injection reports null m[1] coverage and the drain must skip.
			const restoreInjection = contextHandlerInternals.setInjectM0M1PiForTests(
				(_state, _db, _messages) => ({
					injected: true,
					compartmentCount: 1,
					factCount: 0,
					memoryCount: 0,
					skippedVisibleMessages: 0,
					m0Materialized: false,
					m0Reason: null,
					m0Bytes: 35,
					m1Bytes: 518,
					contentionExhausted: false,
					renderedBoundary: { endMessageId: null, ordinal: null },
					m1RenderedCoverage: null,
					syntheticLeadingCount: 0,
				}),
			);
			try {
				seedCompartment(db, sessionId);
				setPendingPiCompactionMarkerState(db, sessionId, {
					firstKeptEntryId: "entry-3",
					endMessageId: "entry-2",
					ordinal: 2,
					tokensBefore: 10,
					summary: "summary",
					publishedAt: 1,
				});
				signalPiDeferredHistoryRefresh(sessionId);
				signalPiPendingMaterialization(sessionId);

				await runDrainPass({
					db,
					sessionId,
					appendCompaction,
					contextPercent: 90,
				});

				expect(appendCompaction).not.toHaveBeenCalled();
				expect(getPendingPiCompactionMarkerState(db, sessionId)).not.toBeNull();
				// The deferred-history signal survives so the next FRESH render
				// (non-fallback) retries the drain instead of losing the marker.
				expect(consumeDeferredHistoryRefresh(sessionId)).toBe(true);
			} finally {
				restoreInjection();
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});

		it("logs rendered-coverage refusal once across repeated materializing passes", async () => {
			const db = createTestDb();
			const sessionId = "ses-pi-marker-coverage-log-once";
			const logger = await import("@magic-context/core/shared/logger");
			const logCalls = spyOn(logger, "sessionLog").mockImplementation(
				() => undefined,
			);
			const restoreInjection = contextHandlerInternals.setInjectM0M1PiForTests(
				() => ({
					injected: true,
					compartmentCount: 1,
					factCount: 0,
					memoryCount: 0,
					skippedVisibleMessages: 0,
					m0Materialized: false,
					m0Reason: null,
					m0Bytes: 2,
					m1Bytes: 2,
					contentionExhausted: false,
					renderedBoundary: { endMessageId: "entry-1", ordinal: 1 },
					m1RenderedCoverage: null,
					syntheticLeadingCount: 0,
				}),
			);
			try {
				seedCompartment(db, sessionId);
				setPendingPiCompactionMarkerState(db, sessionId, {
					firstKeptEntryId: "entry-3",
					endMessageId: "entry-2",
					ordinal: 2,
					tokensBefore: 10,
					summary: "private summary text",
					publishedAt: 1,
				});
				for (let pass = 0; pass < 2; pass++) {
					signalPiDeferredHistoryRefresh(sessionId);
					signalPiDeferredMaterialization(sessionId);
					signalPiPendingMaterialization(sessionId);
					await runDrainPass({
						db,
						sessionId,
						appendCompaction: mock(() => "compact-1"),
						contextPercent: 90,
					});
				}
				const gateLines = logCalls.mock.calls
					.filter(
						([id, message]) =>
							id === sessionId &&
							String(message).includes(
								"gate=rendered-history-not-covering-marker",
							),
					)
					.map(([, message]) => String(message));
				expect(gateLines).toHaveLength(1);
				expect(gateLines[0]).toContain("ordinal=2");
				expect(gateLines[0]).toContain("renderedCoverageOrdinal=1");
				expect(gateLines[0]).not.toContain("private summary text");
				expect(getPendingPiCompactionMarkerState(db, sessionId)).not.toBeNull();
			} finally {
				restoreInjection();
				clearContextHandlerSession(sessionId);
				logCalls.mockRestore();
				closeQuietly(db);
			}
		});

		it("does not log a gate when the context drain succeeds", async () => {
			const db = createTestDb();
			const sessionId = "ses-pi-marker-success-no-gate";
			const logger = await import("@magic-context/core/shared/logger");
			const logCalls = spyOn(logger, "sessionLog").mockImplementation(
				() => undefined,
			);
			const appendCompaction = mock(() => "compact-success");
			try {
				seedCompartment(db, sessionId);
				setPendingPiCompactionMarkerState(db, sessionId, {
					firstKeptEntryId: "entry-3",
					endMessageId: "entry-2",
					ordinal: 2,
					tokensBefore: 10,
					summary: "private summary text",
					publishedAt: 1,
				});
				signalPiDeferredHistoryRefresh(sessionId);
				signalPiDeferredMaterialization(sessionId);
				signalPiPendingMaterialization(sessionId);
				await runDrainPass({
					db,
					sessionId,
					appendCompaction,
					contextPercent: 90,
				});

				expect(appendCompaction).toHaveBeenCalledTimes(1);
				expect(
					logCalls.mock.calls.filter(
						([id, message]) =>
							id === sessionId && String(message).includes("gate="),
					),
				).toHaveLength(0);
			} finally {
				clearContextHandlerSession(sessionId);
				logCalls.mockRestore();
				closeQuietly(db);
			}
		});

		it("logs each unavailable drain dependency once without error contents", async () => {
			const db = createTestDb();
			const logger = await import("@magic-context/core/shared/logger");
			const logCalls = spyOn(logger, "sessionLog").mockImplementation(
				() => undefined,
			);
			const restoreSystemState =
				contextHandlerInternals.setPiEffectiveSystemStateResolverForTests(
					() => {
						throw new Error("private prompt content");
					},
				);
			const cases = [
				{
					sessionId: "ses-pi-marker-no-append-api",
					gate: "append-compaction-unavailable",
					options: {},
				},
				{
					sessionId: "ses-pi-marker-no-branch-api",
					gate: "get-branch-unavailable",
					options: {
						appendCompaction: mock(() => "compact-1"),
						branchAvailable: false,
					},
				},
				{
					sessionId: "ses-pi-marker-no-system-state",
					gate: "folding-system-state-unavailable",
					options: { appendCompaction: mock(() => "compact-1") },
				},
			];
			try {
				for (const scenario of cases) {
					seedCompartment(db, scenario.sessionId);
					setPendingPiCompactionMarkerState(db, scenario.sessionId, {
						firstKeptEntryId: "entry-3",
						endMessageId: "entry-2",
						ordinal: 2,
						tokensBefore: 10,
						summary: "private summary text",
						publishedAt: 1,
					});
					for (let pass = 0; pass < 2; pass++) {
						signalPiDeferredHistoryRefresh(scenario.sessionId);
						signalPiDeferredMaterialization(scenario.sessionId);
						signalPiPendingMaterialization(scenario.sessionId);
						await runDrainPass({
							db,
							sessionId: scenario.sessionId,
							contextPercent: 90,
							...scenario.options,
						});
					}
					const gateLines = logCalls.mock.calls.filter(
						([id, message]) =>
							id === scenario.sessionId &&
							String(message).includes(`gate=${scenario.gate}`),
					);
					expect(gateLines, scenario.gate).toHaveLength(1);
				}
				const markerGateLines = logCalls.mock.calls
					.filter(([, message]) =>
						String(message).startsWith("Pi compaction-marker drain gate="),
					)
					.map(([, message]) => String(message));
				expect(markerGateLines.join("\n")).not.toContain(
					"private prompt content",
				);
				expect(markerGateLines.join("\n")).not.toContain(
					"private summary text",
				);
			} finally {
				restoreSystemState();
				for (const scenario of cases)
					clearContextHandlerSession(scenario.sessionId);
				logCalls.mockRestore();
				closeQuietly(db);
			}
		});

		it("logs equivalence refusal once and excludes persisted prompt text", async () => {
			const db = createTestDb();
			const sessionId = "ses-pi-marker-equivalence-log-once";
			const logger = await import("@magic-context/core/shared/logger");
			const logCalls = spyOn(logger, "sessionLog").mockImplementation(
				() => undefined,
			);
			const foldingPrompt = "private folding prompt";
			const persistedPrompt = "private persisted prompt";
			const makeMessages = () => [
				{
					role: "system",
					content: foldingPrompt,
					toolsAdded: [
						{
							name: "folding-only-tool",
							description: "private folding tool description",
							parameters: { type: "object", properties: {} },
						},
						{
							name: "shared-tool",
							description: "private folding version",
							parameters: { type: "object", properties: {} },
						},
					],
				},
				userMessage("first", 1),
				assistantMessage("second", 2),
				userMessage("third", 3),
			];
			try {
				seedCompartment(db, sessionId);
				setPendingPiCompactionMarkerState(db, sessionId, {
					firstKeptEntryId: "entry-3",
					endMessageId: "entry-2",
					ordinal: 2,
					tokensBefore: 10,
					summary: "private summary text",
					publishedAt: 1,
				});
				for (let pass = 0; pass < 2; pass++) {
					signalPiDeferredHistoryRefresh(sessionId);
					signalPiDeferredMaterialization(sessionId);
					signalPiPendingMaterialization(sessionId);
					await runDrainPass({
						db,
						sessionId,
						messages: makeMessages(),
						entryIds: ["system-entry", "entry-1", "entry-2", "entry-3"],
						appendedEntryFields: {
							systemMessage: {
								role: "system",
								content: persistedPrompt,
								toolsAdded: [
									{
										name: "persisted-only-tool",
										description: "private persisted tool description",
										parameters: { type: "object", properties: {} },
									},
									{
										name: "shared-tool",
										description: "private persisted version",
										parameters: { type: "object", properties: {} },
									},
								],
							},
						},
						appendCompaction: mock(() => "compact-1"),
						contextPercent: 90,
					});
				}
				const gateLines = logCalls.mock.calls
					.filter(
						([id, message]) =>
							id === sessionId &&
							String(message).includes("gate=equivalence-refused"),
					)
					.map(([, message]) => String(message));
				expect(gateLines).toHaveLength(1);
				expect(gateLines.join("\n")).not.toContain(foldingPrompt);
				expect(gateLines.join("\n")).not.toContain(persistedPrompt);
				expect(gateLines.join("\n")).not.toContain("private summary text");
				expect(gateLines[0]).toContain(
					'foldingOnlyTools=["folding-only-tool"]',
				);
				expect(gateLines[0]).toContain(
					'persistedOnlyTools=["persisted-only-tool"]',
				);
				expect(gateLines[0]).toContain('changedTools=["shared-tool"]');
				expect(gateLines[0]).toContain(
					`promptLengthDelta=${new TextEncoder().encode(persistedPrompt).byteLength - new TextEncoder().encode(foldingPrompt).byteLength}`,
				);
				expect(gateLines[0]).toContain(
					`foldingPromptLength=${new TextEncoder().encode(foldingPrompt).byteLength}`,
				);
				expect(gateLines[0]).toContain(
					`persistedPromptLength=${new TextEncoder().encode(persistedPrompt).byteLength}`,
				);
				expect(gateLines.join("\n")).not.toContain(
					"private folding tool description",
				);
				expect(gateLines.join("\n")).not.toContain(
					"private persisted tool description",
				);
			} finally {
				clearContextHandlerSession(sessionId);
				logCalls.mockRestore();
				closeQuietly(db);
			}
		});

		it("logs a failed read-back once and retains the pending marker when the appended entry cannot be read", async () => {
			const db = createTestDb();
			const sessionId = "ses-pi-marker-equivalence-unavailable-log-once";
			const logger = await import("@magic-context/core/shared/logger");
			const logCalls = spyOn(logger, "sessionLog").mockImplementation(
				() => undefined,
			);
			try {
				seedCompartment(db, sessionId);
				setPendingPiCompactionMarkerState(db, sessionId, {
					firstKeptEntryId: "entry-3",
					endMessageId: "entry-2",
					ordinal: 2,
					tokensBefore: 10,
					summary: "private summary text",
					publishedAt: 1,
				});
				for (let pass = 0; pass < 2; pass++) {
					signalPiDeferredHistoryRefresh(sessionId);
					signalPiDeferredMaterialization(sessionId);
					signalPiPendingMaterialization(sessionId);
					await runDrainPass({
						db,
						sessionId,
						appendCompaction: mock(() => "compact-unreadable"),
						omitAppendedCompactionEntry: true,
						contextPercent: 90,
					});
				}
				const gateLines = logCalls.mock.calls.filter(
					([id, message]) =>
						id === sessionId && String(message).includes("gate=manager-threw"),
				);
				expect(gateLines).toHaveLength(1);
				expect(String(gateLines[0]?.[1])).not.toContain("private summary text");
				expect(getPendingPiCompactionMarkerState(db, sessionId)).not.toBeNull();
			} finally {
				clearContextHandlerSession(sessionId);
				logCalls.mockRestore();
				closeQuietly(db);
			}
		});

		it("logs drain exceptions by class and code without their messages", async () => {
			const db = createTestDb();
			const sessionId = "ses-pi-marker-drain-error-metadata";
			const logger = await import("@magic-context/core/shared/logger");
			const logCalls = spyOn(logger, "sessionLog").mockImplementation(
				() => undefined,
			);
			try {
				seedCompartment(db, sessionId);
				setPendingPiCompactionMarkerState(db, sessionId, {
					firstKeptEntryId: "entry-3",
					endMessageId: "entry-2",
					ordinal: 2,
					tokensBefore: 10,
					summary: "private summary text",
					publishedAt: 1,
				});
				db.exec(`
					CREATE TRIGGER fail_pi_marker_clear
					BEFORE UPDATE OF pending_pi_compaction_marker_state ON session_meta
					WHEN OLD.session_id = '${sessionId}'
						AND NEW.pending_pi_compaction_marker_state IS NULL
					BEGIN
						SELECT RAISE(ABORT, 'private drain failure message');
					END;
				`);
				for (let pass = 0; pass < 2; pass++) {
					signalPiDeferredHistoryRefresh(sessionId);
					signalPiDeferredMaterialization(sessionId);
					signalPiPendingMaterialization(sessionId);
					await runDrainPass({
						db,
						sessionId,
						appendCompaction: mock(() => "compact-1"),
						contextPercent: 90,
					});
				}
				const gateLines = logCalls.mock.calls
					.filter(
						([id, message]) =>
							id === sessionId && String(message).includes("gate=drain-threw"),
					)
					.map(([, message]) => String(message));
				expect(gateLines).toHaveLength(1);
				expect(gateLines[0]).toMatch(/errorName="[^"]+"/);
				expect(gateLines[0]).toContain('errorCode="SQLITE_CONSTRAINT_TRIGGER"');
				expect(gateLines.join("\n")).not.toContain(
					"private drain failure message",
				);
				expect(gateLines.join("\n")).not.toContain("private summary text");
				expect(getPendingPiCompactionMarkerState(db, sessionId)).not.toBeNull();
			} finally {
				clearContextHandlerSession(sessionId);
				logCalls.mockRestore();
				closeQuietly(db);
			}
		});

		it("does not fire the drain on a pure defer pass even with coverage present", async () => {
			const db = createTestDb();
			const sessionId = "ses-pi-marker-defer-no-drain";
			const appendCompaction = mock(() => "compact-1");
			// Regression pin for the deferredHistoryDrainEligible gate: a pure
			// SOFT+ defer/replay pass (no history-refresh consumption, no
			// materialization this pass) must never drain — even when the
			// pending marker exists and the injection reports full coverage.
			const restoreInjection = contextHandlerInternals.setInjectM0M1PiForTests(
				(_state, _db, _messages) => ({
					injected: true,
					compartmentCount: 1,
					factCount: 0,
					memoryCount: 0,
					skippedVisibleMessages: 0,
					m0Materialized: false,
					m0Reason: null,
					m0Bytes: 35,
					m1Bytes: 518,
					contentionExhausted: false,
					renderedBoundary: { endMessageId: "entry-2", ordinal: 2 },
					m1RenderedCoverage: { endMessageId: "entry-2", ordinal: 2 },
					syntheticLeadingCount: 0,
				}),
			);
			try {
				seedCompartment(db, sessionId);
				setPendingPiCompactionMarkerState(db, sessionId, {
					firstKeptEntryId: "entry-3",
					endMessageId: "entry-2",
					ordinal: 2,
					tokensBefore: 10,
					summary: "summary",
					publishedAt: 1,
				});
				// Deliberately NO deferred-history / materialization signals and
				// no pressure: this is a replay pass, not a busting pass.

				await runDrainPass({ db, sessionId, appendCompaction });

				expect(appendCompaction).not.toHaveBeenCalled();
				expect(getPendingPiCompactionMarkerState(db, sessionId)).not.toBeNull();
			} finally {
				restoreInjection();
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});
	});
});

describe("collectMessageEntryIdsStrict", () => {
	it("returns null on API unavailable or length mismatch", () => {
		expect(
			collectMessageEntryIdsStrict(
				{ sessionManager: {} } as never,
				1,
				"ses-strict",
			),
		).toBeNull();

		expect(
			collectMessageEntryIdsStrict(
				{
					sessionManager: {
						getBranch: () => [{ type: "message", id: "entry-1" }],
					},
				} as never,
				2,
				"ses-strict",
			),
		).toBeNull();
	});

	it("returns real entry ids and preserves synthetic undefined entries", () => {
		expect(
			collectMessageEntryIdsStrict(
				{
					sessionManager: {
						getBranch: () => [
							{ type: "message", id: "entry-1" },
							{ type: "compaction", firstKeptEntryId: "entry-2" },
							{ type: "message", id: "entry-2" },
						],
					},
				} as never,
				2,
				"ses-strict",
			),
		).toEqual([undefined, "entry-2"]);
	});
});

describe("collectMessageEntryIdsByRef", () => {
	it("returns null when SessionManager API is unavailable", () => {
		expect(
			collectMessageEntryIdsByRef(
				{ sessionManager: {} } as never,
				[userMessage("hi", 1)],
				"ses-ref",
			),
		).toBeNull();
	});

	it("resolves entry ids by reference identity, not by position", () => {
		// Same scenario as production: Pi's `agent.state.messages` and
		// `sessionManager.getBranch()` are in sync. Each event message has
		// a corresponding `type: "message"` branch entry whose `.message`
		// field is the SAME object reference.
		const m1 = userMessage("first", 1);
		const m2 = userMessage("second", 2);
		const m3 = userMessage("third", 3);
		const result = collectMessageEntryIdsByRef(
			{
				sessionManager: {
					getBranch: () => [
						{ type: "message", id: "entry-a", message: m1 },
						{ type: "message", id: "entry-b", message: m2 },
						{ type: "message", id: "entry-c", message: m3 },
					],
				},
			} as never,
			[m1, m2, m3],
			"ses-ref",
		);
		expect(result).toEqual(["entry-a", "entry-b", "entry-c"]);
	});

	it("survives off-by-one length divergence (regression for log-observed bug)", () => {
		// Production bug: Pi's `state.messages.length = N` while
		// `getBranch()` emit-eligible count = N ± 1. The position-based
		// walk in `collectMessageEntryIds` returned a slice with wrong
		// alignment. Reference-based resolution returns the correct
		// id for matched refs and undefined for unmatched, regardless
		// of length divergence.
		const m1 = userMessage("turn-1", 1);
		const m2 = userMessage("turn-2", 2);
		const m3 = userMessage("turn-3", 3);
		// `event.messages` has 3 entries but `getBranch()` only has 2
		// emit-eligible entries — Pi runtime hasn't appended turn-3
		// yet at the moment the context event fires (race window).
		const result = collectMessageEntryIdsByRef(
			{
				sessionManager: {
					getBranch: () => [
						{ type: "message", id: "entry-1", message: m1 },
						{ type: "message", id: "entry-2", message: m2 },
					],
				},
			} as never,
			[m1, m2, m3],
			"ses-ref",
		);
		expect(result).toEqual(["entry-1", "entry-2", undefined]);
	});

	it("survives catastrophic length divergence (issue #81 scenario)", () => {
		// Production bug: another Pi extension (e.g. condensed-milk-pi)
		// mutates `event.messages` in its own context handler, so the
		// messages we see have ZERO ref-identity overlap with the
		// branch entries. Position-based walk would map every index
		// to the wrong id; reference-based walk returns undefined for
		// every slot, leaving the caller's synthesized fallback to
		// handle them.
		const mutated = [
			userMessage("mutated-1", 1),
			userMessage("mutated-2", 2),
			userMessage("mutated-3", 3),
		];
		const branchOriginals = [
			userMessage("original-1", 1),
			userMessage("original-2", 2),
		];
		const result = collectMessageEntryIdsByRef(
			{
				sessionManager: {
					getBranch: () => [
						{ type: "message", id: "entry-a", message: branchOriginals[0] },
						{ type: "message", id: "entry-b", message: branchOriginals[1] },
					],
				},
			} as never,
			mutated,
			"ses-ref",
		);
		// All slots unmapped because no ref identity overlaps.
		expect(result).toEqual([undefined, undefined, undefined]);
	});

	it("resolves cloned message wrappers with fingerprint fallback", () => {
		const original = {
			...userMessage("same text", 10),
			responseId: "resp-1",
		};
		const clone = {
			...userMessage("same text", 10),
			responseId: "resp-1",
		};

		const result = collectMessageEntryIdsByRef(
			{
				sessionManager: {
					getBranch: () => [
						{ type: "message", id: "entry-clone", message: original },
					],
				},
			} as never,
			[clone as never],
			"ses-ref",
		);

		expect(result).toEqual(["entry-clone"]);
	});

	it("does not fingerprint-resolve ambiguous cloned repeated messages", () => {
		const originalA = userMessage("same text", 10);
		const originalB = userMessage("same text", 10);
		const clone = userMessage("same text", 10);

		const result = collectMessageEntryIdsByRef(
			{
				sessionManager: {
					getBranch: () => [
						{ type: "message", id: "entry-a", message: originalA },
						{ type: "message", id: "entry-b", message: originalB },
					],
				},
			} as never,
			[clone],
			"ses-ref",
		);

		expect(result).toEqual([undefined]);
	});

	it("skips non-message entry types and entries with missing fields", () => {
		// `compaction` and `branch_summary` entries are NOT used for
		// ref-mapping (Pi's `buildSessionContext` wraps them in fresh
		// objects per call, so reference matching would fail anyway).
		const m1 = userMessage("user-msg", 1);
		const result = collectMessageEntryIdsByRef(
			{
				sessionManager: {
					getBranch: () => [
						{ type: "model_change", id: "entry-mc" },
						{ type: "thinking_level_change", id: "entry-tlc" },
						{ type: "compaction", id: "entry-comp", firstKeptEntryId: "x" },
						{ type: "branch_summary", id: "entry-bs", summary: "x" },
						{ type: "message", id: "entry-msg", message: m1 },
					],
				},
			} as never,
			[m1],
			"ses-ref",
		);
		expect(result).toEqual(["entry-msg"]);
	});
});

describe("Pi branch projection cache", () => {
	it("rebuilds from a cached ancestor after a branch switch and matches a cold projection", () => {
		const entries = [
			{
				type: "message",
				id: "root",
				parentId: null,
				message: userMessage("root", 1),
			},
			{
				type: "message",
				id: "a",
				parentId: "root",
				message: userMessage("a", 2),
			},
			{ type: "message", id: "b", parentId: "a", message: userMessage("b", 3) },
			{ type: "message", id: "c", parentId: "b", message: userMessage("c", 4) },
			{ type: "message", id: "x", parentId: "a", message: userMessage("x", 5) },
			{ type: "message", id: "y", parentId: "x", message: userMessage("y", 6) },
		];
		const byId = new Map(entries.map((entry) => [entry.id, entry]));
		let leafId = "c";
		let getEntryCalls = 0;
		const context = {
			sessionManager: {
				getLeafId: () => leafId,
				getEntry: (id: string) => {
					getEntryCalls += 1;
					return byId.get(id);
				},
			},
		} as never;

		const initial = contextHandlerInternals.readPiBranchEntriesForContext(
			context,
			"ses-projection",
		);
		expect(initial?.map((entry) => (entry as { id: string }).id)).toEqual([
			"root",
			"a",
			"b",
			"c",
		]);
		expect(getEntryCalls).toBe(4);
		contextHandlerInternals.readPiBranchEntriesForContext(
			context,
			"ses-projection",
		);
		expect(getEntryCalls).toBe(4);

		leafId = "y";
		const switched = contextHandlerInternals.readPiBranchEntriesForContext(
			context,
			"ses-projection",
		);
		expect(getEntryCalls).toBe(6);
		const switchedMessages = (switched ?? []).map((entry) =>
			structuredClone((entry as { message: unknown }).message),
		);
		expect(
			collectMessageEntryIdsByRef(
				{} as never,
				switchedMessages as never[],
				"ses-projection",
				switched ?? undefined,
			),
		).toEqual(["root", "a", "x", "y"]);

		const cold = contextHandlerInternals.readPiBranchEntriesForContext(
			context,
			"ses-projection-cold",
		);
		expect(JSON.stringify(switched)).toBe(JSON.stringify(cold));
		clearContextHandlerSession("ses-projection");
		clearContextHandlerSession("ses-projection-cold");
	});
});

describe("maybeFireHistorian raw provider cleanup", () => {
	it("contains spawned historian and cleanup failures before the parked finalizer", () => {
		const src = readFileSync(
			join(import.meta.dir, "context-handler.ts"),
			"utf8",
		);
		const start = src.indexOf("function spawnPiHistorianRun");
		const end = src.indexOf("function resolvePiAppendCompaction", start);
		const body = src.slice(start, end);
		const catchIndex = body.indexOf(".catch((error) => {");
		const finallyIndex = body.indexOf(".finally(() => {");

		expect(catchIndex).toBeGreaterThan(0);
		expect(finallyIndex).toBeGreaterThan(catchIndex);
		expect(body).toContain("pi historian finalizer failed");
		expect(body).not.toContain(
			"releaseCompartmentLease(db, sessionId, holderId)",
		);
	});

	it("unregisters the raw-message provider in finally when no historian is spawned", () => {
		const src = readFileSync(
			join(import.meta.dir, "context-handler.ts"),
			"utf8",
		);
		const start = src.indexOf("function maybeFireHistorian");
		const end = src.indexOf("interface RunPipelineArgs", start);
		const body = src.slice(start, end);

		expect(body).toContain("let triggered = false");
		expect(body).toContain("if (!trigger.shouldFire)");
		expect(body).toContain("} finally {");
		expect(body).toContain("if (!triggered) unregister();");
	});
});

describe("emergency-scaled boundary retry derives its band from the execute threshold", () => {
	// The retry gate must track escalationBands(T), not literal 80. At T=90 the
	// force band is 92: usage in [80, 92) must NOT trigger the emergency-scaled
	// relaxation (a revert to `usage.percentage >= 80` makes this test fail).
	it("does not relax the boundary below the derived force band at T=90", () => {
		const {
			escalationBands,
		} = require("@magic-context/core/shared/escalation-bands");
		const band = escalationBands(90).forceMaterializationPercentage;
		expect(band).toBe(92);
		// The literal the fix removed sits below the derived band — pin the gap.
		expect(band).toBeGreaterThan(80);
	});
	it("keeps the default-config band at 85 (zero drift for T<=80)", () => {
		const {
			escalationBands,
		} = require("@magic-context/core/shared/escalation-bands");
		expect(escalationBands(65).forceMaterializationPercentage).toBe(85);
		expect(escalationBands(80).forceMaterializationPercentage).toBe(85);
	});
});

it("contract Pi consumed episode reaches 95", async () => {
	const db = createTestDb();
	const sessionId = "audit-pi-episode-95";
	try {
		updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });
		const fake = createFakePi();
		registerPiContextHandler(fake.pi as never, {
			db,
			protectedTokens: 12000,
			heuristics: {},
			scheduler: { executeThresholdPercentage: 65 },
		});
		const handler = fake.handlers.get("context") as (
			event: { messages: never[] },
			ctx: never,
		) => Promise<{ messages: never[] }>;
		const build = () => {
			const messages = [userMessage("start", 1)];
			for (let i = 0; i < 40; i++)
				messages.push(
					assistantToolCall(`audit-call-${i}`, "bash", {}, 2 + i * 2),
					{
						...toolResultMessage(
							`audit-call-${i}`,
							"word ".repeat(2999),
							3 + i * 2,
						),
						toolName: "bash",
					},
				);
			messages.push(userMessage("continue", 100));
			return messages as never[];
		};
		const entryIds = Array.from(
			{ length: build().length },
			(_, i) => `audit-entry-${i}`,
		);
		const pass = (tokens: number) => {
			const messages = build();
			return handler({ messages }, {
				...fakeContext(sessionId, process.cwd(), entryIds, messages),
				getContextUsage: () => ({
					tokens,
					percent: tokens / 1000,
					contextWindow: 100000,
				}),
			} as never);
		};
		const count = () =>
			getTagsBySession(db, sessionId).filter(
				(t) => t.type === "tool" && t.status === "dropped",
			).length;
		await pass(1000);
		updateSessionMeta(db, sessionId, {
			lastResponseTime: Date.now(),
			cacheTtl: "59m",
			lastContextPercentage: 68,
			lastInputTokens: 68000,
		});
		const first = await pass(85000);
		const firstCount = count();
		expect(firstCount).toBeGreaterThan(0);
		const held = await pass(90000);
		expect(count()).toBe(firstCount);
		expect(JSON.stringify(held.messages)).toBe(JSON.stringify(first.messages));
		const escaped = await pass(96000);
		console.log(
			"CONTRACT Pi 85 -> 90 -> 96 dropped",
			firstCount,
			count(),
			"bytesEqualAt95",
			JSON.stringify(escaped.messages) === JSON.stringify(first.messages),
			"sample",
			getEmergencyInputSample(db, sessionId),
		);
		const latchedCount = count();
		const { clearEmergencyDropSample } = await import(
			"@magic-context/core/features/magic-context/storage-meta-persisted"
		);
		clearEmergencyDropSample(db, sessionId);
		await pass(96001);
		console.log("CONTRACT Pi cleared-latch at 96 control dropped", count());
		expect(count()).toBeGreaterThan(firstCount);
		expect(latchedCount).toBeGreaterThan(firstCount);
	} finally {
		clearContextHandlerSession(sessionId);
		closeQuietly(db);
	}
});

it("contract Pi explicit protected drop queues until aged and priced", async () => {
	const db = createTestDb();
	const sessionId = "audit-pi-protected-queue";
	try {
		updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });
		const fake = createFakePi();
		registerPiContextHandler(fake.pi as never, {
			db,
			protectedTokens: 4000,
			heuristics: {},
			scheduler: { executeThresholdPercentage: 65 },
		});
		const handler = fake.handlers.get("context") as (
			event: { messages: never[] },
			ctx: never,
		) => Promise<{ messages: never[] }>;
		let toolCount = 4;
		const pass = () => {
			const messages = [userMessage("start", 1)];
			for (let i = 0; i < toolCount; i++)
				messages.push(
					assistantToolCall(`audit-q-${i}`, "bash", {}, 2 + i * 2),
					{
						...toolResultMessage(
							`audit-q-${i}`,
							"payload ".repeat(1000),
							3 + i * 2,
						),
						toolName: "bash",
					},
				);
			messages.push(userMessage("tail", 100));
			const ids = messages.map((_, i) =>
				i === messages.length - 1 ? "tail-entry" : `entry-${i}`,
			);
			return handler({ messages: messages as never[] }, {
				...fakeContext(sessionId, process.cwd(), ids, messages as never[]),
				getContextUsage: () => ({
					tokens: 10000,
					percent: 10,
					contextWindow: 100000,
				}),
			} as never);
		};
		await pass();
		const target = getTagsBySession(db, sessionId).find(
			(t) => t.type === "tool" && t.messageId === "audit-q-3",
		);
		if (!target) throw new Error("missing protected target");
		queuePendingOp(db, sessionId, target.tagNumber, "drop", 1);
		signalPiPendingMaterialization(sessionId);
		await pass();
		console.log(
			"CONTRACT Pi protected before aging pending",
			getPendingOps(db, sessionId).length,
		);
		expect(getPendingOps(db, sessionId)).toHaveLength(1);
		expect(
			getTagsBySession(db, sessionId).find(
				(t) => t.tagNumber === target.tagNumber,
			)?.status,
		).toBe("active");
		toolCount = 10;
		await pass();
		signalPiPendingMaterialization(sessionId);
		await pass();
		console.log(
			"CONTRACT Pi protected after aging pending",
			getPendingOps(db, sessionId).length,
		);
		expect(getPendingOps(db, sessionId)).toHaveLength(0);
		expect(
			getTagsBySession(db, sessionId).find(
				(t) => t.tagNumber === target.tagNumber,
			)?.status,
		).toBe("dropped");
	} finally {
		clearContextHandlerSession(sessionId);
		closeQuietly(db);
	}
});

it("contract Pi explicit protected drop applies at 95 without aging", async () => {
	const db = createTestDb();
	const sessionId = "contract-pi-explicit95";
	try {
		updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });
		const fake = createFakePi();
		registerPiContextHandler(fake.pi as never, {
			db,
			protectedTokens: 4000,
			heuristics: {},
			scheduler: { executeThresholdPercentage: 65 },
		});
		const handler = fake.handlers.get("context") as (
			event: { messages: never[] },
			ctx: never,
		) => Promise<{ messages: never[] }>;
		const toolCount = 4;
		let tokens = 10000;
		const pass = () => {
			const messages = [userMessage("start", 1)];
			for (let i = 0; i < toolCount; i++)
				messages.push(
					assistantToolCall(`audit-q-${i}`, "bash", {}, 2 + i * 2),
					{
						...toolResultMessage(`audit-q-${i}`, "small output", 3 + i * 2),
						toolName: "bash",
					},
				);
			messages.push(userMessage("tail", 100));
			const ids = messages.map((_, i) =>
				i === messages.length - 1 ? "tail-entry" : `entry-${i}`,
			);
			return handler({ messages: messages as never[] }, {
				...fakeContext(sessionId, process.cwd(), ids, messages as never[]),
				getContextUsage: () => ({
					tokens,
					percent: tokens / 1000,
					contextWindow: 100000,
				}),
			} as never);
		};
		await pass();
		const target = getTagsBySession(db, sessionId).find(
			(t) => t.type === "tool" && t.messageId === "audit-q-3",
		);
		if (!target) throw new Error("missing protected target");
		queuePendingOp(db, sessionId, target.tagNumber, "drop", 1);
		signalPiPendingMaterialization(sessionId);
		await pass();
		console.log(
			"CONTRACT Pi protected before aging pending",
			getPendingOps(db, sessionId).length,
		);
		expect(getPendingOps(db, sessionId)).toHaveLength(1);
		expect(
			getTagsBySession(db, sessionId).find(
				(t) => t.tagNumber === target.tagNumber,
			)?.status,
		).toBe("active");
		tokens = 96000;
		await pass();
		signalPiPendingMaterialization(sessionId);
		await pass();
		console.log(
			"CONTRACT Pi protected after aging pending",
			getPendingOps(db, sessionId).length,
		);
		expect(getPendingOps(db, sessionId)).toHaveLength(0);
		expect(
			getTagsBySession(db, sessionId).find(
				(t) => t.tagNumber === target.tagNumber,
			)?.status,
		).toBe("dropped");
	} finally {
		clearContextHandlerSession(sessionId);
		closeQuietly(db);
	}
});

for (const withTools of [false, true]) {
	it(`contract Pi zero yield stays armed and shared reclaim survives a submargin dip (tools=${withTools})`, async () => {
		const db = createTestDb();
		const sessionId = "contract-pi-text-only";
		try {
			updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				protectedTokens: 4000,
				heuristics: { caveman: { enabled: true, minChars: 100 } },
				scheduler: { executeThresholdPercentage: 65 },
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			let textCount = 0;
			const text =
				"I just really basically wanted to clearly explain the stable cache prefix while pressure remains high. ".repeat(
					8,
				);
			const pass = (tokens: number) => {
				const messages = [userMessage("start", 1)];
				if (withTools && textCount > 0) {
					for (let i = 0; i < 40; i++) {
						if (i === 20)
							for (let j = 0; j < textCount; j++)
								messages.push(userMessage(`${text} item ${j}`, j + 2));
						messages.push(
							assistantToolCall(`cross-${i}`, "bash", { i }, 102 + i * 2),
							{
								...toolResultMessage(
									`cross-${i}`,
									"word ".repeat(2999),
									103 + i * 2,
								),
								toolName: "bash",
							},
						);
					}
				} else {
					for (let j = 0; j < textCount; j++)
						messages.push(userMessage(`${text} item ${j}`, j + 2));
				}
				const ids = messages.map((_, i) => `entry-${i}`);
				return handler({ messages: messages as never[] }, {
					...fakeContext(sessionId, process.cwd(), ids, messages as never[]),
					getContextUsage: () => ({
						tokens,
						percent: tokens / 1000,
						contextWindow: 100000,
					}),
				} as never);
			};
			await pass(1000);
			updateSessionMeta(db, sessionId, {
				lastResponseTime: Date.now(),
				cacheTtl: "59m",
				lastContextPercentage: 68,
				lastInputTokens: 68000,
			});
			await pass(90000);
			expect(getEmergencyInputSample(db, sessionId)).toBe(0);
			textCount = 40;
			await pass(90100);
			expect(
				getTagsBySession(db, sessionId).some((t) => (t.cavemanDepth ?? 0) > 0),
			).toBe(true);
			expect(getEmergencyInputSample(db, sessionId)).toBe(90100);
			expect(
				getTagsBySession(db, sessionId).some(
					(t) => t.type === "tool" && t.status === "dropped",
				),
			).toBe(withTools);
			textCount = 60;
			// A fresh provider response at the dip keeps the TTL scheduler on defer.
			updateSessionMeta(db, sessionId, {
				lastResponseTime: Date.now(),
				cacheTtl: "59m",
				lastContextPercentage: 82,
				lastInputTokens: 82000,
			});
			const dipped = await pass(82000);
			const held = await pass(90200);
			expect(JSON.stringify(held.messages)).toBe(
				JSON.stringify(dipped.messages),
			);
			expect(getEmergencyInputSample(db, sessionId)).toBe(90100);
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});
}

describe("Pi transform_decisions dropped_tokens telemetry", () => {
	it("sums persisted output token counts for dropped tags and records dropped_tokens", async () => {
		const tempDir = createTestTempDirFromPath(
			join(tmpdir(), "pi-dropped-tokens-sum-"),
		);
		const dbPath = join(tempDir, "context.db");
		const db = openDatabase(dbPath);
		const sessionId = "ses-pi-dropped-tokens-sum";
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				protectedTags: 0,
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;

			const msgU = userMessage("user prompt", 1);
			const msgTC = assistantToolCall(
				"tc1",
				"bash",
				{ command: "echo hello" },
				2,
			);
			const msgTR = toolResultMessage("tc1", "hello output", 3);
			const entries = [
				{ id: "e1", type: "message", message: msgU },
				{ id: "e2", type: "message", message: msgTC },
				{ id: "e3", type: "message", message: msgTR },
			];
			const ctx = {
				cwd: tempDir,
				sessionManager: {
					getSessionId: () => sessionId,
					getLeafId: () => entries[entries.length - 1].id,
					getEntry: (id: string) => entries.find((e) => e.id === id),
					getBranch: () => entries,
				},
				getContextUsage: () => ({
					tokens: 70_000,
					percent: 70,
					contextWindow: 100_000,
				}),
			};

			// Pass 1: Tagging
			await handler(
				{ messages: [msgU, msgTC, msgTR] as never[] },
				ctx as never,
			);

			// Persist custom token_count on tool tag #2
			db.prepare(
				"UPDATE tags SET token_count = 250 WHERE session_id = ? AND tag_number = 2",
			).run(sessionId);
			queuePendingOp(db, sessionId, 2, "drop");
			signalPiPendingMaterialization(sessionId);

			// Pass 2: Bust pass applying the drop
			const msgA2 = assistantMessage("assistant turn 2", 4);
			entries.push({ id: "e4", type: "message", message: msgA2 });
			await handler(
				{ messages: [msgU, msgTC, msgTR] as never[] },
				ctx as never,
			);

			// Pass 3: Resolve pending decision into transform_decisions
			const msgA3 = assistantMessage("assistant turn 3", 5);
			entries.push({ id: "e5", type: "message", message: msgA3 });
			await handler(
				{ messages: [msgU, msgTC, msgTR, msgA2] as never[] },
				ctx as never,
			);

			await decisionLogs.__test.waitForWrites(sessionId);

			// The first pass records a row too, bound to e4, the reply to its
			// request. Read the drop pass's row: e5 answered that pass's request.
			const row = db
				.prepare(
					"SELECT session_id, message_id, decision, dropped_count, dropped_tokens FROM transform_decisions WHERE session_id = ? AND message_id = 'e5'",
				)
				.get(sessionId) as
				| {
						session_id: string;
						message_id: string;
						decision: string;
						dropped_count: number;
						dropped_tokens: number;
				  }
				| undefined;

			expect(row).toBeDefined();
			expect(row?.decision).toBe("execute");
			expect(row?.dropped_count).toBe(1);
			expect(row?.dropped_tokens).toBe(250);
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
			rmSync(tempDir, { recursive: true, force: true });
		}
	});

	it("never sends a whole multi-megabyte message array to the exact tokenizer seam during drop pass", async () => {
		const tempDir = createTestTempDirFromPath(
			join(tmpdir(), "pi-dropped-tokens-seam-"),
		);
		const dbPath = join(tempDir, "context.db");
		const db = openDatabase(dbPath);
		const sessionId = "ses-pi-tokenizer-seam";
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				protectedTags: 0,
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;

			const largePayload = "large telemetry fixture content ".repeat(30_000);
			const msgU = userMessage(largePayload, 1);
			const msgTC = assistantToolCall(
				"tc1",
				"bash",
				{ command: "echo test" },
				2,
			);
			const msgTR = toolResultMessage("tc1", "test output", 3);
			const entries = [
				{ id: "e1", type: "message", message: msgU },
				{ id: "e2", type: "message", message: msgTC },
				{ id: "e3", type: "message", message: msgTR },
			];
			const ctx = {
				cwd: tempDir,
				sessionManager: {
					getSessionId: () => sessionId,
					getLeafId: () => entries[entries.length - 1].id,
					getEntry: (id: string) => entries.find((e) => e.id === id),
					getBranch: () => entries,
				},
				getContextUsage: () => ({
					tokens: 70_000,
					percent: 70,
					contextWindow: 100_000,
				}),
			};

			await handler(
				{ messages: [msgU, msgTC, msgTR] as never[] },
				ctx as never,
			);
			db.prepare(
				"UPDATE tags SET token_count = 120 WHERE session_id = ? AND tag_number = 2",
			).run(sessionId);
			queuePendingOp(db, sessionId, 2, "drop");

			const largeThreshold = 500_000;
			const messagesStringLength = JSON.stringify([msgU, msgTC, msgTR]).length;
			expect(messagesStringLength).toBeGreaterThan(largeThreshold);

			const tokenizerInputSizes: number[] = [];
			const tokenizerSpy = spyOn(
				readSessionFormatting,
				"estimateTokens",
			).mockImplementation((text) => {
				tokenizerInputSizes.push(text.length);
				return Math.ceil(text.length / 3.5);
			});
			try {
				const msgA2 = assistantMessage("assistant turn 2", 4);
				entries.push({ id: "e4", type: "message", message: msgA2 });
				await handler(
					{ messages: [msgU, msgTC, msgTR] as never[] },
					ctx as never,
				);

				// Zero tokenizer calls on whole-array serialization
				expect(
					tokenizerInputSizes.filter((size) => size >= largeThreshold),
				).toEqual([]);
			} finally {
				tokenizerSpy.mockRestore();
			}
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
			rmSync(tempDir, { recursive: true, force: true });
		}
	});

	it("keeps execute and following defer bytes pinned while draining the same operations", async () => {
		const tempDir = createTestTempDirFromPath(
			join(tmpdir(), "pi-dropped-tokens-parity-"),
		);
		const dbPath = join(tempDir, "context.db");
		const db = openDatabase(dbPath);
		const sessionId = "ses-pi-wire-parity";
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				protectedTags: 0,
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;

			const msgU = userMessage("user prompt", 1);
			const msgTC = assistantToolCall(
				"tc1",
				"bash",
				{ command: "echo test" },
				2,
			);
			const msgTR = toolResultMessage("tc1", "test output", 3);
			const entries = [
				{ id: "e1", type: "message", message: msgU },
				{ id: "e2", type: "message", message: msgTC },
				{ id: "e3", type: "message", message: msgTR },
			];
			const ctx = {
				cwd: tempDir,
				sessionManager: {
					getSessionId: () => sessionId,
					getLeafId: () => entries[entries.length - 1].id,
					getEntry: (id: string) => entries.find((e) => e.id === id),
					getBranch: () => entries,
				},
				getContextUsage: () => ({
					tokens: 70_000,
					percent: 70,
					contextWindow: 100_000,
				}),
			};

			await handler(
				{ messages: [msgU, msgTC, msgTR] as never[] },
				ctx as never,
			);
			db.prepare(
				"UPDATE tags SET token_count = 120 WHERE session_id = ? AND tag_number = 2",
			).run(sessionId);
			queuePendingOp(db, sessionId, 2, "drop");

			// Execute pass (reduces tag #2)
			const executeResult = await handler(
				{ messages: [msgU, msgTC, msgTR] as never[] },
				ctx as never,
			);
			const executeHash = createHash("sha256")
				.update(JSON.stringify(executeResult.messages))
				.digest("hex");

			// Defer pass (replays dropped status at low context usage)
			const deferCtx = {
				...ctx,
				getContextUsage: () => ({
					tokens: 10_000,
					percent: 10,
					contextWindow: 100_000,
				}),
			};
			const deferResult = await handler(
				{ messages: [msgU, msgTC, msgTR] as never[] },
				deferCtx as never,
			);
			const deferHash = createHash("sha256")
				.update(JSON.stringify(deferResult.messages))
				.digest("hex");

			expect(executeHash).toBe(deferHash);
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
			rmSync(tempDir, { recursive: true, force: true });
		}
	});

	it("constant-mutation test: fails if writer records constant 0 across passes with different reduction masses", async () => {
		const tempDir = createTestTempDirFromPath(
			join(tmpdir(), "pi-const-mutation-test-"),
		);
		const dbPath = join(tempDir, "context.db");
		const db = openDatabase(dbPath);
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				protectedTags: 0,
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;

			// Pass 1: Tag with mass 120
			const session1 = "ses-mass-1";
			const msgU1 = userMessage("user 1", 1);
			const msgTC1 = assistantToolCall("tc1", "bash", { command: "echo 1" }, 2);
			const msgTR1 = toolResultMessage("tc1", "output 1", 3);
			const entries1 = [
				{ id: "e1", type: "message", message: msgU1 },
				{ id: "e2", type: "message", message: msgTC1 },
				{ id: "e3", type: "message", message: msgTR1 },
			];
			const ctx1 = {
				cwd: tempDir,
				sessionManager: {
					getSessionId: () => session1,
					getLeafId: () => entries1[entries1.length - 1].id,
					getEntry: (id: string) => entries1.find((e) => e.id === id),
					getBranch: () => entries1,
				},
				getContextUsage: () => ({
					tokens: 70_000,
					percent: 70,
					contextWindow: 100_000,
				}),
			};
			await handler(
				{ messages: [msgU1, msgTC1, msgTR1] as never[] },
				ctx1 as never,
			);
			db.prepare(
				"UPDATE tags SET token_count = 120 WHERE session_id = ? AND tag_number = 2",
			).run(session1);
			queuePendingOp(db, session1, 2, "drop");
			signalPiPendingMaterialization(session1);

			const msgA1_next = assistantMessage("turn 2", 4);
			entries1.push({ id: "e4", type: "message", message: msgA1_next });
			await handler(
				{ messages: [msgU1, msgTC1, msgTR1] as never[] },
				ctx1 as never,
			);

			const msgA1_resolve = assistantMessage("turn 3", 5);
			entries1.push({ id: "e5", type: "message", message: msgA1_resolve });
			await handler(
				{ messages: [msgU1, msgTC1, msgTR1, msgA1_next] as never[] },
				ctx1 as never,
			);

			// Pass 2: Tag with mass 350
			const session2 = "ses-mass-2";
			const msgU2 = userMessage("user 2", 1);
			const msgTC2 = assistantToolCall("tc2", "bash", { command: "echo 2" }, 2);
			const msgTR2 = toolResultMessage("tc2", "output 2", 3);
			const entries2 = [
				{ id: "e21", type: "message", message: msgU2 },
				{ id: "e22", type: "message", message: msgTC2 },
				{ id: "e23", type: "message", message: msgTR2 },
			];
			const ctx2 = {
				cwd: tempDir,
				sessionManager: {
					getSessionId: () => session2,
					getLeafId: () => entries2[entries2.length - 1].id,
					getEntry: (id: string) => entries2.find((e) => e.id === id),
					getBranch: () => entries2,
				},
				getContextUsage: () => ({
					tokens: 70_000,
					percent: 70,
					contextWindow: 100_000,
				}),
			};
			await handler(
				{ messages: [msgU2, msgTC2, msgTR2] as never[] },
				ctx2 as never,
			);
			db.prepare(
				"UPDATE tags SET token_count = 350 WHERE session_id = ? AND tag_number = 2",
			).run(session2);
			queuePendingOp(db, session2, 2, "drop");
			signalPiPendingMaterialization(session2);

			const msgA2_next = assistantMessage("turn 2", 4);
			entries2.push({ id: "e24", type: "message", message: msgA2_next });
			await handler(
				{ messages: [msgU2, msgTC2, msgTR2] as never[] },
				ctx2 as never,
			);

			const msgA2_resolve = assistantMessage("turn 3", 5);
			entries2.push({ id: "e25", type: "message", message: msgA2_resolve });
			await handler(
				{ messages: [msgU2, msgTC2, msgTR2, msgA2_next] as never[] },
				ctx2 as never,
			);

			await Promise.all([
				decisionLogs.__test.waitForWrites(session1),
				decisionLogs.__test.waitForWrites(session2),
			]);

			// Each session's first pass records a row too, bound to the reply to
			// its request (e4, e24). Read each drop pass's row: e5 and e25 answered
			// those passes' requests.
			const row1 = db
				.prepare(
					"SELECT dropped_tokens, dropped_count FROM transform_decisions WHERE session_id = ? AND message_id = 'e5'",
				)
				.get(session1) as
				| { dropped_tokens: number; dropped_count: number }
				| undefined;
			const row2 = db
				.prepare(
					"SELECT dropped_tokens, dropped_count FROM transform_decisions WHERE session_id = ? AND message_id = 'e25'",
				)
				.get(session2) as
				| { dropped_tokens: number; dropped_count: number }
				| undefined;

			expect(row1).toBeDefined();
			expect(row2).toBeDefined();
			expect(row1?.dropped_count).toBe(1);
			expect(row2?.dropped_count).toBe(1);

			// NON-VACUITY BREAK: a constant 0 writer fails here
			expect(row1?.dropped_tokens).not.toBe(row2?.dropped_tokens);
			expect(row1?.dropped_tokens).toBe(120);
			expect(row2?.dropped_tokens).toBe(350);
		} finally {
			clearContextHandlerSession("ses-mass-1");
			clearContextHandlerSession("ses-mass-2");
			closeQuietly(db);
			rmSync(tempDir, { recursive: true, force: true });
		}
	});
});

it("019de471 decision rows hold execute batches until the publication opportunity", async () => {
	const db = createTestDb();
	const sessionId = "019de471-ride-observer";
	const decisions: boolean[] = [];
	const restoreObserver =
		contextHandlerInternals.setMutationGateObserverForTests((snapshot) =>
			decisions.push(snapshot.shouldApplyPendingOps),
		);
	let restoreHistorian: (() => void) | undefined;
	try {
		const fake = createFakePi();
		registerPiContextHandler(fake.pi as never, {
			db,
			protectedTags: 0,
			injection: { injectionBudgetTokens: 10000 },
			scheduler: { executeThresholdPercentage: 60 },
		});
		const handler = fake.handlers.get("context") as (
			event: { messages: never[] },
			ctx: never,
		) => Promise<{ messages: never[] }>;
		const pass = (percent: number) => {
			const messages = [
				userMessage("keep", 1),
				assistantMessage("queued evidence", 2),
			];
			return handler({ messages: messages as never[] }, {
				...fakeContext(
					sessionId,
					process.cwd(),
					["entry-1", "entry-2"],
					messages,
				),
				getContextUsage: () => ({
					tokens: percent * 1000,
					percent,
					contextWindow: 100000,
				}),
			} as never);
		};
		await pass(20);
		const baseline = await pass(20);
		queuePendingOp(db, sessionId, 2, "drop");
		decisions.length = 0;
		const first = await pass(65);
		restoreHistorian = contextHandlerInternals.setInFlightHistorianForTests(
			sessionId,
			new Promise(() => undefined),
		);
		const second = await pass(60);
		expect(JSON.stringify(first.messages)).toBe(
			JSON.stringify(baseline.messages),
		);
		expect(JSON.stringify(second.messages)).toBe(
			JSON.stringify(baseline.messages),
		);
		appendCompartments(db, sessionId, [
			{
				sequence: 0,
				startMessage: 1,
				endMessage: 1,
				title: "Published history",
				content: "U: keep",
				startMessageId: "entry-1",
				endMessageId: "entry-1",
			},
		]);
		signalPiDeferredHistoryRefresh(sessionId);
		signalPiDeferredMaterialization(sessionId);
		await pass(60);
		expect(decisions).toEqual([false, false, true]);
		expect(getPendingOps(db, sessionId)).toHaveLength(0);
		await pass(60);
		expect(decisions).toEqual([false, false, true, false]);
	} finally {
		restoreHistorian?.();
		restoreObserver();
		clearContextHandlerSession(sessionId);
		closeQuietly(db);
	}
});

it("Pi queued agent batches consume only one force episode", async () => {
	const db = createTestDb();
	const sessionId = "pi-ride-force-batches";
	try {
		const fake = createFakePi();
		registerPiContextHandler(fake.pi as never, { db, protectedTags: 0 });
		const handler = fake.handlers.get("context") as (
			event: { messages: never[] },
			ctx: never,
		) => Promise<{ messages: never[] }>;
		const pass = () =>
			handler(
				{
					messages: [
						userMessage("keep", 1),
						assistantMessage("first", 2),
						assistantMessage("second", 3),
					] as never[],
				},
				{
					...fakeContext(sessionId),
					getContextUsage: () => ({
						tokens: 90000,
						percent: 90,
						contextWindow: 100000,
					}),
				} as never,
			);
		await pass();
		queuePendingOp(db, sessionId, 2, "drop");
		const first = await pass();
		expect(getPendingOps(db, sessionId)).toHaveLength(0);
		queuePendingOp(db, sessionId, 3, "drop");
		const held = await pass();
		expect(getPendingOps(db, sessionId)).toHaveLength(1);
		expect(JSON.stringify(held.messages)).toBe(JSON.stringify(first.messages));
		signalPiPendingMaterialization(sessionId);
		await pass();
		expect(getPendingOps(db, sessionId)).toHaveLength(0);
	} finally {
		clearContextHandlerSession(sessionId);
		closeQuietly(db);
	}
});

it("Pi four pure defer passes preserve served bytes and durable drop state", async () => {
	const db = createTestDb();
	const sessionId = "pi-four-defer-replay";
	try {
		const fake = createFakePi();
		registerPiContextHandler(fake.pi as never, { db, protectedTags: 0 });
		const handler = fake.handlers.get("context") as (
			event: { messages: never[] },
			ctx: never,
		) => Promise<{ messages: never[] }>;
		const pass = async () => {
			const result = await handler(
				{
					messages: [
						userMessage("keep", 1),
						assistantMessage("spent", 2),
					] as never[],
				},
				fakeContext(sessionId) as never,
			);
			return JSON.stringify({
				messages: result.messages,
				status: getTagsBySession(db, sessionId).map((tag) => [
					tag.tagNumber,
					tag.status,
				]),
				pending: getPendingOps(db, sessionId).length,
			});
		};
		await pass();
		queuePendingOp(db, sessionId, 2, "drop", 1);
		signalPiPendingMaterialization(sessionId);
		await pass();
		const baseline = await pass();
		const snapshots: string[] = [];
		for (let index = 0; index < 4; index++) {
			const snapshot = await pass();
			expect(snapshot).toBe(baseline);
			snapshots.push(snapshot);
		}
		console.log(
			"RIDE_REPLAY_PI",
			createHash("sha256").update(JSON.stringify(snapshots)).digest("hex"),
		);
	} finally {
		clearContextHandlerSession(sessionId);
		closeQuietly(db);
	}
});

function registerPiContextHandler(
	...args: Parameters<typeof registerPiContextHandlerImpl>
) {
	return registerPiContextHandlerImpl(args[0], {
		...args[1],
		historianContextLimit: args[1].historianContextLimit ?? 1_000_000,
		historianChunkTokens: args[1].historianChunkTokens ?? 32_000,
		historian: args[1].historian
			? {
					...args[1].historian,
					historianContextLimit:
						args[1].historian.historianContextLimit ?? 1_000_000,
				}
			: undefined,
	});
}

describe("Pi Channel 1 reminder copy changes", () => {
	// Pi's tool_result hook appends the reminder as its own text block, and Pi stores
	// the result with it. Every later context pass serves the stored bytes, so a
	// reminder worded with the copy of an earlier release must keep replaying
	// verbatim; only a newly fired reminder may carry the current copy.
	const SUPERSEDED_REMINDER =
		"\n\n<system-reminder>\nHousekeeping: 16 spent tool outputs (~90k tokens) are reclaimable — make a ctx_reduce pass at a natural stopping point.\noldest reclaimable: §1§ Read.\n</system-reminder>";

	it("replays a reminder served with superseded copy byte-identically and mints new ones with the current copy", async () => {
		const db = createTestDb();
		const sessionId = "ses-pi-reminder-copy";
		const buildMessages = () => [
			userMessage("start", 1),
			assistantToolCall("call-copy", "Read", { filePath: "/tmp/copy.ts" }, 2),
			{
				...toolResultMessage("call-copy", "file contents", 3),
				content: [
					{ type: "text", text: "file contents" },
					{ type: "text", text: SUPERSEDED_REMINDER },
				],
			},
			assistantMessage("read it", 4),
		];
		try {
			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, { db, protectedTags: 0 });
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: never[] }>;
			const pass = async () => {
				const result = await handler(
					{ messages: buildMessages() as never[] },
					fakeContext(sessionId) as never,
				);
				return JSON.stringify(result.messages);
			};
			const sha = (value: string) =>
				createHash("sha256").update(value).digest("hex");

			await pass();
			const passA = await pass();
			const passB = await pass();
			// Compare the JSON-escaped body without its surrounding quotes, because the
			// served block carries a tag prefix ahead of it.
			expect(passA).toContain(JSON.stringify(SUPERSEDED_REMINDER).slice(1, -1));
			expect(sha(passB)).toBe(sha(passA));

			setPiChannel1Baseline(sessionId, {
				baselineU: 80_000,
				baselineT: 180_000,
				turnDeltaU: 0,
				turnDeltaT: 0,
				usableWindow: 128_000,
				realUserTurnCount: 1,
				baselineGeneration: 1,
				computedAt: 1,
				evaluable: true,
				generationInvalidated: false,
				baselineParts: [],
				contentSignature: "copy",
				reducedSinceRefresh: false,
				oldestReclaimableToolTags: [],
			});
			// A result that already carries a reminder never gets a second, re-worded one.
			expect(
				maybeChannel1ReminderForToolResult({
					db,
					sessionId,
					toolName: "Read",
					content: [
						{ type: "text", text: "file contents" },
						{ type: "text", text: SUPERSEDED_REMINDER },
					],
				}),
			).toBeNull();
			const fresh = maybeChannel1ReminderForToolResult({
				db,
				sessionId,
				toolName: "Read",
				content: [{ type: "text", text: "next file" }],
			});
			expect(fresh?.text).toContain(
				"spent tool outputs (~80k tokens) are reclaimable. Make a ctx_reduce pass now over the outputs you've already used, then continue.",
			);
			expect(fresh?.text).not.toContain("natural stopping point");
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});
});

// Claude Opus 5.5 binds each thinking block to every byte served before it. The
// busting pass that renders a drop removes the thinking its edit invalidated,
// and the next defer pass serves the same prefix bytes.
describe("Pi proactive strip of invalidated thinking", () => {
	const opusAssistant = (
		thinking: string,
		text: string,
		timestamp: number,
	): Record<string, unknown> => ({
		...assistantMessage(text, timestamp),
		content: [
			{ type: "thinking", thinking, thinkingSignature: `sig-${thinking}` },
			{ type: "text", text },
		],
		provider: "anthropic",
		model: "claude-opus-5-5",
	});
	const buildMessages = (withFreshTurn: boolean) => [
		userMessage("drop this request", 1),
		opusAssistant("first thought", "first answer", 2),
		userMessage("second request", 3),
		opusAssistant("second thought", "second answer", 4),
		userMessage("third request", 5),
		...(withFreshTurn
			? [
					opusAssistant("third thought", "third answer", 6),
					userMessage("fourth request", 7),
				]
			: []),
	];
	const entryIdsFor = (withFreshTurn: boolean) => [
		"entry-u1",
		"entry-a1",
		"entry-u2",
		"entry-a2",
		"entry-u3",
		...(withFreshTurn ? ["entry-a3", "entry-u4"] : []),
	];
	const thinkingIn = (message: unknown): number =>
		(
			((message as { content?: unknown }).content ?? []) as {
				type?: string;
			}[]
		).filter?.((part) => part.type === "thinking").length ?? 0;
	const sha256 = (value: unknown) =>
		createHash("sha256").update(JSON.stringify(value)).digest("hex");
	it("issue 643 REVIEW skeleton retirement strips later signed thinking on the same rebuild", async () => {
		const db = createTestDb();
		const sessionId = "pi-retirement-before-signed-thinking";
		const fake = createFakePi();
		try {
			getOrCreateSessionMeta(db, sessionId);
			updateSessionMeta(db, sessionId, {
				isSubagent: true,
				piStableIdScheme: 1,
				lastResponseTime: Date.now(),
				cacheTtl: "59m",
			});
			registerPiContextHandler(fake.pi as never, {
				db,
				protectedTags: 0,
				heuristics: { keepReasoningTokens: 100000 },
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: unknown[] }>;
			const source: Record<string, unknown>[] = [userMessage("work", 1)];
			const entryIds = ["start"];
			for (let i = 0; i < 21; i++) {
				source.push(
					assistantToolCall(
						`call-${i}`,
						"bash",
						{ command: `echo ${i}` },
						2 + i * 2,
					),
					toolResultMessage(`call-${i}`, `output ${i}`, 3 + i * 2),
				);
				entryIds.push(`assistant-${i}`, `result-${i}`);
			}
			source.push(userMessage("explain the results", 50));
			entryIds.push("explain");
			const pass = async (percent: number) => {
				const messages = structuredClone(source);
				return (
					await handler({ messages: messages as never[] }, {
						...fakeContext(
							sessionId,
							process.cwd(),
							entryIds,
							messages as never,
						),
						model: {
							provider: "anthropic",
							id: "claude-opus-5-5",
							contextWindow: 100000,
						},
						getContextUsage: () => ({
							tokens: percent * 1000,
							percent,
							contextWindow: 100000,
						}),
					} as never)
				).messages;
			};
			await pass(20);
			const dropped = getTagsBySession(db, sessionId).find(
				(tag) => tag.type === "tool" && tag.messageId === "call-0",
			);
			if (!dropped) throw new Error("missing first tool tag");
			// Reconstruct a recent dropped call: keep its invocation and replace
			// only the result with a placeholder.
			updateTagStatus(db, sessionId, dropped.tagNumber, "dropped");
			updateTagDropMode(db, sessionId, dropped.tagNumber, "skeleton_real");
			await pass(20);
			// The later signature covers every preceding byte, including the kept
			// invocation and placeholder result; removing either invalidates it.
			source.push(
				opusAssistant("later signed thought", "explanation", 51),
				userMessage("continue", 52),
			);
			entryIds.push("later-thinking", "continue");
			const baseline = await pass(20);
			expect(
				baseline.reduce((sum, message) => sum + thinkingIn(message), 0),
			).toBe(1);
			const rebuilt = await pass(70);
			expect(
				getTagsBySession(db, sessionId).find(
					(tag) => tag.tagNumber === dropped.tagNumber,
				)?.dropMode,
			).toBe("full");
			expect(JSON.stringify(rebuilt)).not.toContain('"id":"call-0"');
			expect(JSON.stringify(rebuilt)).not.toContain('"toolCallId":"call-0"');
			// Removing the earlier call/result invalidates the later signature.
			expect(
				rebuilt.reduce((sum, message) => sum + thinkingIn(message), 0),
			).toBe(0);
			expect(
				getMergedReasoningStrippedIds(db, sessionId).has(
					thinkingBindingRecoveryFrozenId("later-thinking"),
				),
			).toBe(true);
			expect(JSON.stringify(await pass(20))).toBe(JSON.stringify(rebuilt));
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});
	for (const [lane, isSubagent, executePercent, name] of [
		[
			"image",
			true,
			70,
			"issue 619 Pi terminal image edit keeps earlier signed thinking and actual-edit telemetry",
		],
		[
			"stale",
			true,
			70,
			"issue 619 Pi terminal stale edit keeps earlier signed thinking and actual-edit telemetry",
		],
		[
			"image",
			false,
			96,
			"issue 619 Pi primary terminal image edit keeps earlier signed thinking and actual-edit telemetry",
		],
	] as const) {
		it(name, async () => {
			const db = createTestDb();
			const sessionId = `pi-terminal-${lane}`;
			const fake = createFakePi();
			const telemetry = spyOn(decisionLogs, "recordPendingPiTransformDecision");
			try {
				getOrCreateSessionMeta(db, sessionId);
				updateSessionMeta(db, sessionId, {
					isSubagent,
					piStableIdScheme: 1,
					cacheTtl: "59m",
					lastResponseTime: Date.now(),
				});
				registerPiContextHandler(fake.pi as never, {
					db,
					protectedTags: 0,
					heuristics: { clearReasoningAge: 999 },
				});
				const handler = fake.handlers.get("context") as (
					event: { messages: never[] },
					ctx: never,
				) => Promise<{ messages: unknown[] }>;
				const build = () => {
					const edits =
						lane === "image"
							? [
									{
										...userMessage("image request", 4),
										content: [
											{
												type: "image",
												mimeType: "image/png",
												data: "a".repeat(220),
											},
										],
									},
								]
							: Array.from({ length: 4 }, (_, index) => [
									assistantToolCall(
										`terminal-${index}`,
										"ctx_reduce",
										{ drop: "1" },
										index * 2 + 4,
									),
									{
										...toolResultMessage(
											`terminal-${index}`,
											"Queued",
											index * 2 + 5,
										),
										toolName: "ctx_reduce",
									},
								]).flat();
					const messages = [
						userMessage("one", 1),
						opusAssistant("signed one", "answer one", 2),
						userMessage("two", 3),
						...edits,
						userMessage("three", 19),
						assistantMessage("plain answer", 20),
					];
					return {
						messages,
						entryIds: messages.map((_, index) => `entry-${index}`),
					};
				};
				const pass = async (percent: number, warmOnly = false) => {
					const { messages, entryIds } = build();
					if (warmOnly) {
						messages.splice(1);
						entryIds.splice(1);
					}
					const result = await handler({ messages: messages as never[] }, {
						...fakeContext(
							sessionId,
							process.cwd(),
							entryIds,
							messages as never,
						),
						model: { provider: "anthropic", id: "claude-opus-5-5" },
						getContextUsage: () => ({
							tokens: percent * 1000,
							percent,
							contextWindow: 100000,
						}),
					} as never);
					return result.messages;
				};
				await pass(20, !isSubagent);
				const baseline = await pass(20);
				expect(
					baseline.reduce((sum, message) => sum + thinkingIn(message), 0),
				).toBe(1);
				if (lane === "image") {
					const max = Math.max(
						...getTagsBySession(db, sessionId).map((tag) => tag.tagNumber),
					);
					insertTag(db, sessionId, "off-branch-drop", "tool", 10, max + 1);
					updateTagStatus(db, sessionId, max + 1, "dropped");
				}
				telemetry.mockClear();
				const edited = await pass(executePercent);
				expect(
					edited.reduce((sum, message) => sum + thinkingIn(message), 0),
				).toBe(1);
				expect(sha256(edited.slice(0, 3))).toBe(sha256(baseline.slice(0, 3)));
				expect(sha256(edited)).not.toBe(sha256(baseline));
				expect(telemetry).toHaveBeenCalledTimes(1);
				telemetry.mockClear();
				for (const percent of [20, executePercent])
					expect(sha256(await pass(percent))).toBe(sha256(edited));
				expect(telemetry).not.toHaveBeenCalled();
			} finally {
				telemetry.mockRestore();
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});
	}

	for (const lane of ["image", "stale reduce", "sentinel"] as const) {
		it(`issue 619 Pi ${lane} first application invalidates thinking and replay is not a new edit`, async () => {
			const db = createTestDb();
			const sessionId = `pi-first-application-${lane}`;
			const fake = createFakePi();
			const telemetry = spyOn(decisionLogs, "recordPendingPiTransformDecision");
			try {
				getOrCreateSessionMeta(db, sessionId);
				updateSessionMeta(db, sessionId, {
					isSubagent: true,
					piStableIdScheme: 1,
					cacheTtl: "59m",
					lastResponseTime: Date.now(),
				});
				registerPiContextHandler(fake.pi as never, {
					db,
					protectedTags: 0,
					heuristics: { clearReasoningAge: 999 },
				});
				const handler = fake.handlers.get("context") as (
					event: { messages: never[] },
					ctx: never,
				) => Promise<{ messages: unknown[] }>;
				const build = () => {
					const head =
						lane === "image"
							? [
									{
										...userMessage("image request", 1),
										content: [
											{
												type: "image",
												mimeType: "image/png",
												data: "a".repeat(220),
											},
										],
									},
								]
							: lane === "sentinel"
								? [assistantMessage("[dropped §1§]", 1)]
								: Array.from({ length: 4 }, (_, index) => [
										assistantToolCall(
											`reduce-${index}`,
											"ctx_reduce",
											{ drop: "1" },
											index * 2 + 1,
										),
										{
											...toolResultMessage(
												`reduce-${index}`,
												"Queued",
												index * 2 + 2,
											),
											toolName: "ctx_reduce",
										},
									]).flat();
					const messages = [
						...head,
						userMessage("first request", 10),
						opusAssistant("signed one", "answer one", 11),
						userMessage("second request", 12),
						opusAssistant("signed two", "answer two", 13),
						userMessage("next real turn", 14),
					];
					return {
						messages,
						entryIds: messages.map((_, index) => `entry-${index}`),
					};
				};
				const pass = async (percent: number) => {
					const { messages, entryIds } = build();
					expect(
						isPrefixBoundThinkingModel("anthropic", "claude-opus-5-5"),
					).toBe(true);
					const result = await handler({ messages: messages as never[] }, {
						...fakeContext(
							sessionId,
							process.cwd(),
							entryIds,
							messages as never,
						),
						model: { provider: "anthropic", id: "claude-opus-5-5" },
						getContextUsage: () => ({
							tokens: percent * 1000,
							percent,
							contextWindow: 100000,
						}),
					} as never);
					return result.messages;
				};
				await pass(20);
				const baseline = await pass(20);
				expect(
					baseline.reduce((sum, message) => sum + thinkingIn(message), 0),
				).toBe(2);
				telemetry.mockClear();
				if (lane === "image") {
					const max = Math.max(
						...getTagsBySession(db, sessionId).map((tag) => tag.tagNumber),
					);
					insertTag(db, sessionId, "off-branch-drop", "tool", 10, max + 1);
					updateTagStatus(db, sessionId, max + 1, "dropped");
				}
				// Pi's splicing placeholder discovery stays restricted to refresh.
				if (lane === "sentinel") signalPiHistoryRefresh(sessionId);
				const applied = await pass(70);
				expect(sha256(applied)).not.toBe(sha256(baseline));
				expect(
					applied.reduce((sum, message) => sum + thinkingIn(message), 0),
				).toBe(0);
				expect(telemetry).toHaveBeenCalledTimes(1);
				telemetry.mockClear();
				for (const percent of [20, 70]) {
					const replay = await pass(percent);
					expect(sha256(replay)).toBe(sha256(applied));
				}
				expect(telemetry).not.toHaveBeenCalled();
			} finally {
				telemetry.mockRestore();
				clearContextHandlerSession(sessionId);
				closeQuietly(db);
			}
		});
	}

	it("strips on the busting pass that renders a drop and replays on the defer pass", async () => {
		const db = createTestDb();
		const sessionId = "ses-pi-proactive-thinking";
		const fake = createFakePi();
		try {
			registerPiContextHandler(fake.pi as never, { db, heuristics: {} });
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: unknown[] } | undefined>;
			const pass = async (withFreshTurn: boolean) => {
				const messages = buildMessages(withFreshTurn);
				const result = await handler({ messages: messages as never[] }, {
					...fakeContext(
						sessionId,
						process.cwd(),
						entryIdsFor(withFreshTurn),
						messages as never,
					),
					model: { provider: "anthropic", id: "claude-opus-5-5" },
				} as never);
				return (result?.messages ?? messages) as unknown[];
			};

			// The first render busts the cache, so it already strips all thinking.
			const first = await pass(false);
			expect(first.map(thinkingIn)).toEqual([0, 0, 0, 0, 0]);

			const dropped = getTagsBySession(db, sessionId).find(
				(tag) => tag.messageId === "entry-u1:p0",
			);
			if (!dropped) throw new Error("missing tag for the first user message");
			updateTagStatus(db, sessionId, dropped.tagNumber, "dropped");
			signalPiPendingMaterialization(sessionId);
			const busting = await pass(false);
			expect(textOf(busting[0] as never)).toBe(
				`[dropped §${dropped.tagNumber}§]`,
			);
			expect(busting.map(thinkingIn)).toEqual([0, 0, 0, 0, 0]);
			expect(getMergedReasoningStrippedIds(db, sessionId)).toEqual(
				new Set([
					"binding_mismatch:entry-a1",
					"binding_mismatch:entry-a2",
					"binding_mismatch_order:end",
				]),
			);

			const defer = await pass(true);
			expect(sha256(defer.slice(0, busting.length))).toBe(sha256(busting));
			// Thinking produced after the strip is kept.
			expect(thinkingIn(defer[5])).toBe(1);
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});

	// Strict binding does not permit removing an older block while a newer
	// signature is kept. Only a real prefix rewrite can remove them together.
	it("an unheld pressure pass of an open signed turn strips every signed block, and a prefix rewrite after the turn strips them all", async () => {
		const db = createTestDb();
		const sessionId = "ses-pi-trim-only";
		const fake = createFakePi();
		try {
			registerPiContextHandler(fake.pi as never, {
				db,
				heuristics: { keepReasoningTokens: 200 },
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<{ messages: unknown[] } | undefined>;
			// The age clear empties a block (every Pi serializer then drops it); a
			// strip removes it. Either way it leaves no thinking text.
			const liveThinking = (message: unknown): number => {
				const content = (message as { content?: unknown }).content;
				if (!Array.isArray(content)) return 0;
				return (content as { type?: string; thinking?: string }[]).filter(
					(part) => part.type === "thinking" && part.thinking !== "",
				).length;
			};
			const build = (turns: number) => {
				const messages: Record<string, unknown>[] = [];
				const entryIds: string[] = [];
				for (let turn = 0; turn < turns; turn++) {
					messages.push(userMessage(`request ${turn}`, turn * 2 + 1));
					entryIds.push(`entry-u${turn}`);
					messages.push({
						...opusAssistant(`thought ${turn}`, `answer ${turn}`, turn * 2 + 2),
						usage: { reasoning: 100 },
					});
					entryIds.push(`entry-a${turn}`);
				}
				return { messages, entryIds };
			};
			const pass = async (
				turns: number,
				percent: number,
				completed = false,
			) => {
				const { messages, entryIds } = build(turns);
				if (completed) {
					messages.push(userMessage(`request ${turns}`, turns * 2 + 1));
					entryIds.push(`entry-u${turns}`);
				}
				const result = await handler({ messages: messages as never[] }, {
					...fakeContext(sessionId, process.cwd(), entryIds, messages as never),
					model: { provider: "anthropic", id: "claude-opus-5-5" },
					getContextUsage: () => ({
						tokens: percent * 1000,
						percent,
						contextWindow: 100_000,
					}),
				} as never);
				return (result?.messages ?? messages) as unknown[];
			};

			// Price the initial strip after the two turns have ended, not inside
			// a held thinking turn whose work would spill into the force pass.
			await pass(2, 10, true);
			// Eight newer turns arrive on defer passes and keep their thinking.
			const served = await pass(10, 10);
			expect(served.slice(4).map(liveThinking)).toEqual(
				Array.from({ length: 16 }, (_, i) => i % 2),
			);
			const strippedBefore = getMergedReasoningStrippedIds(db, sessionId);

			// The open turn is above the hold cap (65% + 10), so it is not held,
			// and its first bust (this 96% emergency pass) strips every signed
			// block whatever it edits. Earlier revisions held the turn and kept
			// every block on a pressure-only pass; an unheld bust of a prefix-bound
			// signed turn is now always treated as a prefix rewrite.
			const trim = await pass(10, 96);
			expect(trim.map(liveThinking).every((count) => count === 0)).toBe(true);
			expect(
				[...getMergedReasoningStrippedIds(db, sessionId)].length,
			).toBeGreaterThan([...strippedBefore].length);

			const defer = await pass(10, 10);
			expect(sha256(defer)).toBe(sha256(trim));

			// "Clear or shorten an earlier `tool_result`" (or any earlier content)
			// invalidates every later block: a pass that trims and renders a drop
			// strips them all.
			const dropped = getTagsBySession(db, sessionId).find(
				(tag) => tag.messageId === "entry-u3:p0",
			);
			if (!dropped) throw new Error("missing tag for an older user message");
			updateTagStatus(db, sessionId, dropped.tagNumber, "dropped");
			signalPiPendingMaterialization(sessionId);
			const dropPass = await pass(10, 96, true);
			// Complete the active turn before introducing the external old-user
			// drop. Its genuine prefix rewrite must omit every older signature.
			expect(dropPass.map(liveThinking).every((count) => count === 0)).toBe(
				true,
			);
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
		}
	});
});
it("Pi protected results refuse a successful no-op reclaim before transport", async () => {
	const db = createTestDb();
	const sessionId = "pi-protected-pre-send-refusal";
	const fake = createFakePi();
	Object.assign(fake.pi, { getAllTools: () => [] });
	registerPiContextHandler(fake.pi as never, {
		db,
		protectedTools: { custom: 8 },
		protectedTags: 0,
		heuristics: {},
		injection: { injectionBudgetTokens: 10000 },
	});
	const handler = fake.handlers.get("context") as Parameters<typeof runPass>[0];
	const messages = [userMessage("start", 1)];
	for (let n = 1; n <= 8; n++)
		messages.push(assistantToolCall(`custom-${n}`, "custom", {}, n * 2), {
			...toolResultMessage(`custom-${n}`, "word ".repeat(20000), n * 2 + 1),
			toolName: "custom",
		});
	const ctx = {
		...fakeContext(sessionId),
		getSystemPrompt: () => "You are helpful.",
		model: {
			provider: "anthropic",
			id: "claude-fable-5-1",
			contextWindow: 50000,
		},
		getContextUsage: () => ({
			tokens: 100000,
			percent: 200,
			contextWindow: 50000,
		}),
	};
	try {
		await expect(
			handler({ messages: messages as never[] }, ctx as never),
		).rejects.toMatchObject({
			code: "protected_tool_results_over_limit",
			message:
				"The tool results kept by protected_tools are larger than this model's context window, so this turn was not sent. Lower the protected_tools counts.",
		});
	} finally {
		clearContextHandlerSession(sessionId);
		closeQuietly(db);
	}
});

it("Pi healthy send admits an uncalibrated protected result above the fit upper-envelope limit", async () => {
	const db = createTestDb();
	const sessionId = "pi-uncalibrated-protected-admission";
	const fake = createFakePi();
	Object.assign(fake.pi, { getAllTools: () => [] });
	registerPiContextHandler(fake.pi as never, {
		db,
		protectedTools: { custom: 1 },
		protectedTags: 0,
		heuristics: {},
		injection: { injectionBudgetTokens: 10000 },
	});
	const handler = fake.handlers.get("context") as Parameters<typeof runPass>[0];
	const messages = [
		userMessage("start", 1),
		assistantToolCall("custom-1", "custom", {}, 2),
		{
			...toolResultMessage("custom-1", "word ".repeat(8000), 3),
			toolName: "custom",
		},
	];
	const ctx = {
		...fakeContext(sessionId),
		getSystemPrompt: () => "You are helpful.",
		model: {
			provider: "unmeasured-provider",
			id: "unmeasured-model",
			// Injected guidance plus visible tool text prove at least 16,386 tokens.
			// A 20k window keeps this test about an inflated estimate, not input
			// whose proven minimum already exceeds the model's window.
			contextWindow: 20000,
		},
		getContextUsage: () => ({
			tokens: 8000,
			percent: 50,
			contextWindow: 20000,
		}),
	};
	try {
		const result = await handler(
			{ messages: messages as never[] },
			ctx as never,
		);
		expect(JSON.stringify(result)).toContain("word word");
	} finally {
		clearContextHandlerSession(sessionId);
		closeQuietly(db);
	}
});

it("native Pi final fence refuses proven prose overflow without protected tools", async () => {
	const db = createTestDb();
	const sessionId = "pi-prose-fit-fence";
	const fake = createFakePi();
	Object.assign(fake.pi, { getAllTools: () => [] });
	registerPiContextHandler(fake.pi as never, {
		db,
		protectedTags: 0,
		injection: { injectionBudgetTokens: 10000 },
	});
	const handler = fake.handlers.get("context") as Parameters<typeof runPass>[0];
	try {
		await expect(
			handler(
				{ messages: [userMessage("word ".repeat(100000), 1)] as never[] },
				{
					...fakeContext(sessionId),
					getSystemPrompt: () => "You are helpful.",
					model: { provider: "mock", id: "mock", contextWindow: 50000 },
				} as never,
			),
		).rejects.toThrow("this turn was not sent");
	} finally {
		clearContextHandlerSession(sessionId);
		closeQuietly(db);
	}
});

it("native Pi upper-only metadata pressure reclaims but serves fitting custom text", async () => {
	const db = createTestDb();
	const sessionId = "pi-metadata-fit-pressure";
	const fake = createFakePi();
	Object.assign(fake.pi, { getAllTools: () => [] });
	registerPiContextHandler(fake.pi as never, {
		db,
		protectedTags: 0,
		injection: { injectionBudgetTokens: 10000 },
	});
	const handler = fake.handlers.get("context") as Parameters<typeof runPass>[0];
	const custom = {
		role: "custom",
		content: [
			{ type: "text", text: "small visible notice" },
			{ type: "extension-metadata", details: "x".repeat(1000000) },
		],
		customType: "notice",
		timestamp: 1,
	};
	expect(
		classifyPiOutgoingFit(
			estimatePiOutgoingInputTokens(
				[custom],
				{
					modelKey: "mock/mock",
					systemTokens: 100,
					toolDefinitionTokens: 0,
				},
				undefined,
				50000,
			),
			50000,
		),
	).toBe("upper-estimate-pressure");
	try {
		const result = await handler(
			{ messages: [custom, userMessage("continue", 2)] as never[] },
			{
				...fakeContext(sessionId),
				getSystemPrompt: () => "You are helpful.",
				model: { provider: "mock", id: "mock", contextWindow: 50000 },
			} as never,
		);
		expect(result?.messages?.some((message) => message.role === "custom")).toBe(
			true,
		);
	} finally {
		clearContextHandlerSession(sessionId);
		closeQuietly(db);
	}
});

it("unknown-limit overflow floors pressure after the raw-branch guard discards a reading above 95 percent", async () => {
	const db = createTestDb();
	const sessionId = "pi-raw-recovery-floor";
	const fake = createFakePi();
	const lines: string[] = [];
	const log = spyOn(loggerModule, "sessionLog").mockImplementation(
		(_id, ...parts) => {
			lines.push(parts.join(" "));
		},
	);
	registerPiContextHandler(fake.pi as never, { db });
	const handler = fake.handlers.get("context") as Parameters<typeof runPass>[0];
	const messages = [
		userMessage("completed request", 1),
		assistantMessage("completed answer", 2),
		userMessage("resume", 3),
	];
	const base = fakeContext(
		sessionId,
		process.cwd(),
		["u1", "a1", "u2"],
		messages,
	);
	const ctx = {
		...base,
		model: { provider: "mock", id: "mock", contextWindow: 272000 },
		getContextUsage: () => ({
			tokens: 1748000,
			percent: 642,
			contextWindow: 272000,
		}),
		sessionManager: {
			...base.sessionManager,
			getBranch: () => [
				...base.sessionManager.getBranch(),
				{ type: "context_edit", id: "retry-edit" },
			],
		},
	};
	try {
		recordOverflowDetected(db, sessionId, undefined, "mock/mock");
		await expect(
			handler({ messages: messages as never[] }, ctx as never),
		).rejects.toThrow("unknown-usage");
		expect(
			lines.some((line) =>
				line.includes("overflow recovery flag set — bumping percentage to 95%"),
			),
		).toBe(true);
		expect(lines.some((line) => line.includes("EMERGENCY=true"))).toBe(true);
	} finally {
		log.mockRestore();
		clearContextHandlerSession(sessionId);
		closeQuietly(db);
	}
});

it("headless proven overflow joins its background historian before refusing", async () => {
	const db = createTestDb();
	const sessionId = "pi-headless-fit-join";
	const fake = createFakePi();
	Object.assign(fake.pi, { getAllTools: () => [] });
	const historianStarted = Promise.withResolvers<void>();
	const publish = Promise.withResolvers<void>();
	const run = spyOn(piHistorian, "runPiHistorian").mockImplementation(
		async () => {
			historianStarted.resolve();
			await publish.promise;
		},
	);
	registerPiContextHandler(fake.pi as never, {
		db,
		protectedTags: 0,
		injection: { injectionBudgetTokens: 10000 },
		historian: {
			runner: {} as SubagentRunner,
			model: "test/model",
			historianChunkTokens: 20000,
			executeThresholdPercentage: 65,
			protectedTags: 0,
		},
	});
	const handler = fake.handlers.get("context") as Parameters<typeof runPass>[0];
	const messages = Array.from({ length: 12 }, (_, i) =>
		i % 2
			? assistantMessage("done", i + 1)
			: userMessage(i === 0 ? "word ".repeat(100000) : "continue", i + 1),
	);
	try {
		const pass = track(
			handler({ messages: messages as never[] }, {
				...fakeContext(
					sessionId,
					process.cwd(),
					messages.map((_, i) => `m${i + 1}`),
					messages,
				),
				hasUI: false,
				getSystemPrompt: () => "You are helpful.",
				model: { provider: "mock", id: "mock", contextWindow: 50000 },
				modelRegistry: {
					find: (provider: string, id: string) =>
						provider === "test" && id === "model"
							? { contextWindow: 16_384, maxTokens: 2_048 }
							: undefined,
				},
				getContextUsage: () => ({
					tokens: 45000,
					percent: 90,
					contextWindow: 50000,
				}),
			} as never),
		);
		try {
			await Promise.race([
				historianStarted.promise,
				pass.promise.catch(() => {}),
			]);
			await hostTurn();
			expect(run).toHaveBeenCalledTimes(1);
			expect(pass.settled()).toBe(false);
		} finally {
			// The transform continues after its historian exits. Let it finish
			// before the spy and database are torn down, even on assertion failure.
			publish.resolve();
			await pass.promise.catch(() => {});
		}
		await expect(pass.promise).rejects.toThrow("this turn was not sent");
		const deps = run.mock.calls[0]?.[0];
		expect(deps?.resolveHostContextLimit?.("test/model")).toBe(16_384);
		expect(deps?.resolveHostOutputLimit?.("test/model")).toBe(2_048);
	} finally {
		publish.resolve();
		await awaitInFlightHistorians(sessionId);
		run.mockRestore();
		clearContextHandlerSession(sessionId);
		closeQuietly(db);
	}
});

it("invalidates pre-publication pressure through repeated Pi turns without discarding fresh pressure", async () => {
	const db = createTestDb();
	const sessionId = "pi-stale-published-pressure";
	const fake = createFakePi();
	const logger = await import("@magic-context/core/shared/logger");
	const log = spyOn(logger, "sessionLog").mockImplementation(() => {});
	const clock = spyOn(Date, "now").mockReturnValue(1_800_000_000_000);
	const timers = startSqliteRetryClock();
	let joining: (() => void) | undefined;
	const gatedHistorian = () => {
		const gate = Promise.withResolvers<void>();
		const then = gate.promise.then.bind(gate.promise);
		Object.assign(gate.promise, {
			// biome-ignore lint/suspicious/noThenProperty: observe when the pass subscribes to the historian wait.
			then: (...args: Parameters<typeof gate.promise.then>) => {
				joining?.();
				return then(...args);
			},
		});
		return gate;
	};
	const slow = gatedHistorian();
	const stillSlow = gatedHistorian();
	let restoreHistorian: (() => void) | undefined;
	try {
		registerPiContextHandler(fake.pi as never, { db, protectedTags: 0 });
		const handler = fake.handlers.get("context") as (
			event: { messages: never[] },
			ctx: never,
		) => Promise<{ messages: never[] }>;
		const attempt = async () => {
			const messages = [
				userMessage("Continue", 1),
				assistantMessage("Earlier work", 2),
			];
			try {
				await handler({ messages: messages as never[] }, {
					...fakeContext(
						sessionId,
						process.cwd(),
						["entry-1", "entry-2"],
						messages,
					),
					getContextUsage: () => ({
						tokens: 97_000,
						percent: 97,
						contextWindow: 100_000,
					}),
				} as never);
				return "provider";
			} catch (error) {
				expect(error).toMatchObject({ name: "PiDegradedPassError" });
				expect(String(error)).toContain("stage=emergency historian");
				// The historian wait ran out: the shared refusal wording says so.
				expect(String(error)).toContain("This turn was not sent: ");
				return "refused";
			}
		};
		const attemptThroughDeadline = async () => {
			const waiting = Promise.withResolvers<void>();
			joining = waiting.resolve;
			const result = attempt();
			if (
				await Promise.race([
					waiting.promise.then(() => true),
					result.then(() => false),
				])
			)
				await timers.advance(PI_CONTEXT_BUDGET.workMs);
			joining = undefined;
			return result;
		};
		await attempt();
		clock.mockReturnValue(Date.now() + 100);
		updateSessionMeta(db, sessionId, {
			lastResponseTime: Date.now(),
			cacheTtl: "59m",
			lastInputTokens: 97_000,
			lastContextPercentage: 97,
		});
		restoreHistorian = contextHandlerInternals.setInFlightHistorianForTests(
			sessionId,
			slow.promise,
		);
		expect(await attemptThroughDeadline()).toBe("refused");
		clock.mockReturnValue(Date.now() + 100);
		appendCompartments(db, sessionId, [
			{
				sequence: 0,
				startMessage: 1,
				endMessage: 1,
				startMessageId: "entry-1",
				endMessageId: "entry-1",
				title: "Earlier work",
				content: "Earlier work was summarized.",
			},
		]);
		slow.resolve();
		// Keep another slow background run present, so stale pressure would
		// enter the blocking join even after the publication has landed.
		restoreHistorian();
		restoreHistorian = contextHandlerInternals.setInFlightHistorianForTests(
			sessionId,
			stillSlow.promise,
		);
		const turns = [
			await attemptThroughDeadline(),
			await attemptThroughDeadline(),
			await attemptThroughDeadline(),
		];
		console.log(`Pi post-publication turns: ${turns.join(", ")}`);
		expect(turns).toEqual(["provider", "provider", "provider"]);
		expect(getOrCreateSessionMeta(db, sessionId).lastInputTokens).toBe(0);
		expect(
			log.mock.calls.some(([, line]) =>
				String(line).includes("refused turn recovery"),
			),
		).toBe(true);
		clock.mockReturnValue(Date.now() + 100);
		updateSessionMeta(db, sessionId, {
			lastResponseTime: Date.now(),
			lastInputTokens: 97_000,
			lastContextPercentage: 97,
		});
		expect(await attemptThroughDeadline()).toBe("refused");
	} finally {
		slow.resolve();
		stillSlow.resolve();
		restoreHistorian?.();
		timers.restore();
		clock.mockRestore();
		log.mockRestore();
		clearContextHandlerSession(sessionId);
		closeQuietly(db);
	}
});
