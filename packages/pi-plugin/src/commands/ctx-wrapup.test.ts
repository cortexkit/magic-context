/// <reference types="bun-types" />

import {
	afterEach,
	beforeEach,
	describe,
	expect,
	it,
	mock,
	spyOn,
} from "bun:test";
import { join } from "node:path";
import { MagicContextConfigSchema } from "@magic-context/core/config/schema/magic-context";
import {
	acquireCompartmentLease,
	COMPARTMENT_LEASE_TTL_MS,
	releaseCompartmentLease,
} from "@magic-context/core/features/magic-context/compartment-lease";
import {
	appendCompartments,
	getCompartments,
	getLastCompartmentEndMessage,
} from "@magic-context/core/features/magic-context/compartment-storage";
import { resolveProjectIdentity } from "@magic-context/core/features/magic-context/memory/project-identity";
import { promoteSessionFactsDurable } from "@magic-context/core/features/magic-context/memory/promotion";
import { getMemoriesByProject } from "@magic-context/core/features/magic-context/memory/storage-memory";
import { runMigrations } from "@magic-context/core/features/magic-context/migrations";
import {
	getHistorianFailureState,
	getPendingOps,
	insertTag,
	loadProtectedTailMeta,
	updateSessionMeta,
} from "@magic-context/core/features/magic-context/storage";
import { initializeDatabase } from "@magic-context/core/features/magic-context/storage-db";
import {
	getOverflowState,
	getPendingPiCompactionMarkerState,
	getWrapupInProgressState,
	recordOverflowDetected,
	setPendingPiCompactionMarkerState,
} from "@magic-context/core/features/magic-context/storage-meta-persisted";
import { getSubagentInvocations } from "@magic-context/core/features/magic-context/storage-subagent-invocations";
import { recordChildInvocation } from "@magic-context/core/features/magic-context/subagent-token-capture";
import {
	clearProducerModelObservations,
	observeProducerModelsForTest,
} from "@magic-context/core/hooks/magic-context/producer-window-test-support";
import {
	hasRawMessageProvider,
	setRawMessageProvider,
} from "@magic-context/core/hooks/magic-context/read-session-chunk";
import * as logger from "@magic-context/core/shared/logger";
import { Database } from "@magic-context/core/shared/sqlite";
import { closeQuietly } from "@magic-context/core/shared/sqlite-helpers";
import type {
	SubagentRunner,
	SubagentRunOptions,
} from "@magic-context/core/shared/subagent-runner";
import { createTestTempDir } from "@magic-context/core/shared/test-temp-dir";
import {
	consumeDeferredHistoryRefresh,
	consumeDeferredMaterialization,
	consumePendingMaterialization,
} from "../context-handler";
import { resolveHistorianFromConfig } from "../index";
import { __setPiHarnessKindForTesting } from "../pi-harness-kind";
import { buildPiHistorianCommandOptions } from "../pi-historian-command-options";
import { recordPiProvenFloorModel } from "../pi-proven-floor";
import { readPiSessionMessages } from "../read-session-pi";
import {
	parseWrapupArgs,
	type RegisterCtxWrapupDeps,
	registerCtxWrapupCommand,
	runPiWrapup,
} from "./ctx-wrapup";

function createDb(): Database {
	const db = new Database(":memory:");
	initializeDatabase(db);
	runMigrations(db);
	return db;
}

function branch(count: number) {
	return Array.from({ length: count }, (_, index) => ({
		id: `m-${index + 1}`,
		type: "message",
		timestamp: index + 1,
		message: {
			role: "user",
			content: `message ${index + 1} alpha beta gamma delta`,
		},
	}));
}

function ctx(sessionId: string, source: number | unknown[] = 8) {
	const entries = typeof source === "number" ? branch(source) : source;
	return {
		cwd: "/tmp/pi-wrapup",
		model: {
			provider: "anthropic",
			id: "claude",
			contextWindow: 200_000,
			maxTokens: 4_096,
		},
		sessionManager: {
			getSessionId: () => sessionId,
			getBranch: () => entries,
		},
		getContextUsage: () => ({ contextWindow: 20, tokens: 1, percent: 1 }),
		ui: { setStatus() {} },
	} as never;
}

function fencedToolArcBranch(): unknown[] {
	return [
		{
			id: "m-1",
			type: "message",
			timestamp: 1,
			message: {
				role: "assistant",
				content: [
					{
						type: "toolCall",
						id: "call-1",
						name: "bash",
						arguments: { cmd: "echo start" },
					},
				],
			},
		},
		{
			id: "m-2",
			type: "message",
			timestamp: 2,
			message: {
				role: "assistant",
				content: [{ type: "text", text: "assistant while tool is pending" }],
			},
		},
		{
			id: "m-3",
			type: "message",
			timestamp: 3,
			message: {
				role: "assistant",
				content: [{ type: "text", text: "more assistant while pending" }],
			},
		},
		{
			id: "m-4",
			type: "message",
			timestamp: 4,
			message: {
				role: "toolResult",
				toolCallId: "call-1",
				toolName: "bash",
				content: [{ type: "text", text: "tool output" }],
			},
		},
		{
			id: "m-5",
			type: "message",
			timestamp: 5,
			message: {
				role: "assistant",
				content: [{ type: "text", text: "assistant after tool result" }],
			},
		},
		{
			id: "m-6",
			type: "message",
			timestamp: 6,
			message: { role: "user", content: "protected live tail" },
		},
	];
}

function pi() {
	const sent: Array<{ message: { content: string } }> = [];
	return {
		api: {
			sendMessage(message: { content: string }) {
				sent.push({ message });
			},
		} as never,
		sent,
	};
}

function registerablePi() {
	const handlers = new Map<
		string,
		(args: string, ctx: never) => Promise<void>
	>();
	const sent: Array<{ message: { content: string } }> = [];
	const api = {
		sendMessage(message: { content: string }) {
			sent.push({ message });
		},
		registerCommand(
			name: string,
			options: { handler: (args: string, ctx: never) => Promise<void> },
		) {
			handlers.set(name, options.handler);
		},
	};
	return { api, handlers, sent };
}

function appendRange(
	db: Database,
	sessionId: string,
	start: number,
	end: number,
): void {
	if (end < start) return;
	appendCompartments(db, sessionId, [
		{
			sequence: getCompartments(db, sessionId).length,
			startMessage: start,
			endMessage: end,
			startMessageId: `m-${start}`,
			endMessageId: `m-${end}`,
			title: `Pi ${start}-${end}`,
			content: `Pi ${start}-${end}`,
		},
	]);
}

function deps(
	db: Database,
	overrides: Partial<RegisterCtxWrapupDeps> = {},
): RegisterCtxWrapupDeps {
	return {
		db,
		runner: {} as never,
		historianModel: "test/model",
		historianChunkTokens: 10,
		memoryEnabled: false,
		autoPromote: false,
		runPiHistorianForWrapup: mock(async (args) => {
			const sessionId = args.sessionId;
			const start = getLastCompartmentEndMessage(db, sessionId) + 1;
			const end = Math.min(
				args.boundarySnapshot.eligibleEndOrdinal - 1,
				start + 2,
			);
			appendRange(db, sessionId, start, end);
			args.onPublished?.();
		}),
		...overrides,
	};
}

describe("Pi /ctx-wrapup", () => {
	it("parses optional positive messages_to_keep", () => {
		expect(parseWrapupArgs("")).toEqual({ ok: true, messagesToKeep: 20 });
		expect(parseWrapupArgs(" 7 ")).toEqual({ ok: true, messagesToKeep: 7 });
		expect(parseWrapupArgs("0").ok).toBe(false);
		expect(parseWrapupArgs("two").ok).toBe(false);
	});

	it.each([
		{ label: "configured", maxOutputTokens: 65_536, expected: 65_536 },
		{ label: "unset", maxOutputTokens: undefined, expected: undefined },
	])("passes the $label historian output cap to each wrapup run", async ({
		maxOutputTokens,
		expected,
	}) => {
		const db = createDb();
		try {
			const sessionId = `pi-wrapup-output-cap-${String(expected ?? "unset")}`;
			const seenCaps: Array<number | undefined> = [];
			const runPiHistorianForWrapup = mock(async (args) => {
				seenCaps.push(args.maxOutputTokens);
				const start = getLastCompartmentEndMessage(db, sessionId) + 1;
				appendRange(
					db,
					sessionId,
					start,
					args.boundarySnapshot.eligibleEndOrdinal - 1,
				);
				args.onPublished?.();
			});
			const result = await runPiWrapup(
				pi().api,
				deps(db, {
					historianMaxOutputTokens: maxOutputTokens,
					runPiHistorianForWrapup,
				}),
				ctx(sessionId, 8),
				sessionId,
				2,
			);

			expect(result).not.toContain("Magic Wrapup — Partial");
			expect(seenCaps.length).toBeGreaterThan(0);
			expect(seenCaps.every((cap) => cap === expected)).toBe(true);
		} finally {
			closeQuietly(db);
		}
	});

	it("passes Pi and OMP boot and live /ctx-wrapup caps to the historian runner", async () => {
		const scenarios: Array<{
			name: string;
			bootCap?: number;
			liveCap?: number;
			live: boolean;
			expected: number;
		}> = [
			{
				name: "configured boot",
				bootCap: 65_536,
				live: false,
				expected: 65_536,
			},
			{
				name: "live update",
				bootCap: 4096,
				liveCap: 65_536,
				live: true,
				expected: 65_536,
			},
			{ name: "unset boot", live: false, expected: 32_000 },
		];
		for (const harness of ["pi", "omp"] as const) {
			for (const [index, scenario] of scenarios.entries()) {
				const db = createDb();
				const sessionId = `pi-command-wrapup-output-cap-${harness}-${index}`;
				const configFor = (maxTokens?: number) =>
					MagicContextConfigSchema.parse({
						historian: {
							...(maxTokens === undefined ? {} : { maxTokens }),
							[harness]: { model: `test/no-window-${sessionId}` },
						},
					});
				const bootConfig = configFor(scenario.bootCap);
				const optionsFor = (config: ReturnType<typeof configFor>) =>
					buildPiHistorianCommandOptions(
						resolveHistorianFromConfig(config, harness),
						config,
					);
				const bootOptions = optionsFor(bootConfig);
				const liveOptions = scenario.live
					? optionsFor(configFor(scenario.liveCap))
					: undefined;
				const seenCaps: Array<number | undefined> = [];
				const runner = {
					run: async (options: { maxOutputTokens?: number }) => {
						seenCaps.push(options.maxOutputTokens);
						return {
							ok: false as const,
							reason: "model_failed" as const,
							error: "synthetic output-cap test failure",
							durationMs: 1,
						};
					},
				};
				const baseDeps = deps(db, {
					...bootOptions,
					runner: runner as never,
					runPiHistorianForWrapup: undefined,
				});
				const commandDeps = {
					...baseDeps,
					...(liveOptions
						? {
								resolveRuntimeDeps: () => ({
									...baseDeps,
									...liveOptions,
								}),
							}
						: {}),
				};
				const { api, handlers } = registerablePi();
				try {
					registerCtxWrapupCommand(api as never, commandDeps);
					const commandContext = {
						...ctx(sessionId, 8),
						getContextUsage: () => ({
							contextWindow: 200_000,
							tokens: 1,
							percent: 0,
						}),
					};
					await handlers.get("ctx-wrapup")?.("2", commandContext as never);

					expect(
						seenCaps.length,
						`${harness} ${scenario.name}`,
					).toBeGreaterThan(0);
					expect(
						seenCaps.every((cap) => cap === scenario.expected),
						`${harness} ${scenario.name}`,
					).toBe(true);
				} finally {
					closeQuietly(db);
				}
			}
		}
	});

	it("promotes facts from every non-final wrapup window and skips only the final window", async () => {
		const db = createDb();
		try {
			const sessionId = "pi-wrapup-multi-promotion";
			const project = resolveProjectIdentity("/tmp/pi-wrapup");
			const forceKeepFlags: boolean[] = [];
			const runPiHistorianForWrapup = mock(async (args) => {
				const finalWindow = args.forceKeepLastCompartment === true;
				forceKeepFlags.push(finalWindow);
				const chunkNumber = forceKeepFlags.length;
				if (!finalWindow) {
					promoteSessionFactsDurable(db, sessionId, project, [
						{
							category: "PROJECT_RULES",
							content: `Durable Pi wrapup fact from chunk ${chunkNumber}.`,
						},
					]);
				}
				const start = Math.max(
					1,
					getLastCompartmentEndMessage(db, sessionId) + 1,
				);
				const end = args.boundarySnapshot.eligibleEndOrdinal - 1;
				appendRange(db, sessionId, start, end);
				args.onPublished?.();
			});

			const longBranch = branch(12).map((entry) => ({
				...entry,
				message: {
					...entry.message,
					content: `${entry.message.content} ${"alpha beta gamma delta ".repeat(5_000)}`,
				},
			}));
			const result = await runPiWrapup(
				pi().api,
				deps(db, { runPiHistorianForWrapup }),
				ctx(sessionId, longBranch),
				sessionId,
				3,
			);

			expect(result).not.toContain("Magic Wrapup — Partial");
			expect(forceKeepFlags.length).toBeGreaterThan(1);
			expect(forceKeepFlags.at(-1)).toBe(true);
			expect(forceKeepFlags.slice(0, -1).every((flag) => !flag)).toBe(true);
			const promoted = getMemoriesByProject(db, project).map(
				(memory) => memory.content,
			);
			expect(promoted).toHaveLength(forceKeepFlags.length - 1);
			expect(promoted).not.toContain(
				`Durable Pi wrapup fact from chunk ${forceKeepFlags.length}.`,
			);
		} finally {
			closeQuietly(db);
		}
	});

	it("refuses subagent sessions", async () => {
		const db = createDb();
		try {
			const sessionId = "pi-subagent-wrapup";
			updateSessionMeta(db, sessionId, { isSubagent: true });
			const runPiHistorianForWrapup = mock(async () => {});

			const result = await runPiWrapup(
				pi().api,
				deps(db, { runPiHistorianForWrapup }),
				ctx(sessionId, 8),
				sessionId,
				2,
			);

			expect(result).toContain("only available in primary sessions");
			expect(runPiHistorianForWrapup).not.toHaveBeenCalled();
		} finally {
			closeQuietly(db);
		}
	});

	it("stops on no progress and releases the durable marker", async () => {
		const db = createDb();
		try {
			const sessionId = "pi-no-progress";
			const result = await runPiWrapup(
				pi().api,
				deps(db, {
					runPiHistorianForWrapup: mock(async () => {}),
				}),
				ctx(sessionId, 8),
				sessionId,
				2,
			);

			expect(result).toContain("## Magic Wrapup — Partial");
			expect(result).toContain("No forward progress");
			expect(result).toContain("Run /ctx-wrapup again to continue");
			const row = db
				.prepare(
					"SELECT wrapup_in_progress_state FROM session_meta WHERE session_id = ?",
				)
				.get(sessionId) as { wrapup_in_progress_state: string | null } | null;
			expect(row?.wrapup_in_progress_state ?? null).toBeNull();
		} finally {
			closeQuietly(db);
		}
	});

	it("bounds waiting for a foreign compartment lease and clears the wrapup marker", async () => {
		const db = createDb();
		try {
			const sessionId = "pi-wrapup-lease-timeout";
			const foreignHolder = "foreign-lease-holder";
			expect(
				acquireCompartmentLease(db, sessionId, foreignHolder),
			).not.toBeNull();
			const runPiHistorianForWrapup = mock(async () => {});

			const result = await runPiWrapup(
				pi().api,
				deps(db, {
					runPiHistorianForWrapup,
					wrapupLeaseWaitTimeoutMs: 0,
				}),
				ctx(sessionId, 8),
				sessionId,
				2,
			);

			expect(result).toContain("## Magic Wrapup — Partial");
			expect(result).toContain("Timed out waiting");
			expect(runPiHistorianForWrapup).not.toHaveBeenCalled();
			expect(getWrapupInProgressState(db, sessionId)).toBeNull();
			releaseCompartmentLease(db, sessionId, foreignHolder);
		} finally {
			closeQuietly(db);
		}
	});

	it("shutdown interrupts the lease wait and releases the wrapup marker", async () => {
		const db = createDb();
		const sessionId = "pi-wrapup-shutdown-wait";
		const controller = new AbortController();
		try {
			expect(acquireCompartmentLease(db, sessionId, "foreign")).not.toBeNull();
			const run = runPiWrapup(
				pi().api,
				deps(db, {
					shutdownSignal: controller.signal,
					wrapupLeaseWaitTimeoutMs: 60_000,
				}),
				ctx(sessionId, 8),
				sessionId,
				2,
			);
			await Promise.resolve();
			controller.abort();
			const result = await run;
			expect(result).toContain("## Magic Wrapup — Partial");
			expect(getWrapupInProgressState(db, sessionId)).toBeNull();
		} finally {
			closeQuietly(db);
		}
	});

	it("contains SQLITE_BUSY while releasing a wrapup compartment lease", async () => {
		const { dir, cleanup } = createTestTempDir(
			"mc-test-temp-dir-helper-",
			"pi-wrapup-lease-release-",
		);
		const path = join(dir, "context.db");
		const db = new Database(path);
		initializeDatabase(db);
		runMigrations(db);
		db.exec("PRAGMA busy_timeout = 1");
		const blocker = new Database(path);
		blocker.exec("PRAGMA busy_timeout = 1");
		const sessionId = "pi-wrapup-release-contention";
		const now = 2_000_000;
		const nowSpy = spyOn(Date, "now").mockImplementation(() => now);
		let holderId = "";
		let resolveRun!: () => void;
		const underlyingRun = new Promise<void>((resolve) => {
			resolveRun = resolve;
		});
		const runPiHistorianForWrapup = mock(async (args) => {
			holderId = args.compartmentLeaseHolderId ?? "";
			const start = getLastCompartmentEndMessage(db, sessionId) + 1;
			appendRange(
				db,
				sessionId,
				start,
				args.boundarySnapshot.eligibleEndOrdinal - 1,
			);
			await underlyingRun;
		});
		let blockerTransactionOpen = false;
		let releaseFailure: string | undefined;
		const logSpy = spyOn(logger, "sessionLog").mockImplementation(
			(_sid, message) => {
				if (!message.startsWith("lease release failed (")) return;
				releaseFailure = message;
				blocker.exec("ROLLBACK");
				blockerTransactionOpen = false;
			},
		);
		try {
			const wrapup = runPiWrapup(
				pi().api,
				deps(db, { runPiHistorianForWrapup }),
				ctx(sessionId, 8),
				sessionId,
				2,
			);
			while (runPiHistorianForWrapup.mock.calls.length === 0)
				await Promise.resolve();
			expect(holderId).not.toBe("");

			blocker.exec("BEGIN IMMEDIATE");
			blockerTransactionOpen = true;
			resolveRun();

			await expect(wrapup).resolves.toContain("## Magic Wrapup");
			expect(releaseFailure).toMatch(
				/^lease release failed \(.+\); row expires on its TTL$/,
			);
			nowSpy.mockImplementation(() => now + COMPARTMENT_LEASE_TTL_MS + 1);
			expect(
				acquireCompartmentLease(db, sessionId, "replacement-holder"),
			).not.toBeNull();
		} finally {
			if (blockerTransactionOpen) blocker.exec("ROLLBACK");
			logSpy.mockRestore();
			nowSpy.mockRestore();
			closeQuietly(blocker);
			closeQuietly(db);
			cleanup();
		}
	});

	it("signals an explicit refresh only after successful wrapup publication", async () => {
		const db = createDb();
		try {
			const sessionId = "pi-wrapup-signals";
			const result = await runPiWrapup(
				pi().api,
				deps(db, {
					runPiHistorianForWrapup: mock(async (args) => {
						appendRange(
							db,
							sessionId,
							1,
							args.boundarySnapshot.eligibleEndOrdinal - 1,
						);
						args.onPublished?.();
						expect(consumePendingMaterialization(sessionId)).toBe(false);
					}),
				}),
				ctx(sessionId, 8),
				sessionId,
				2,
			);

			expect(result).toContain(
				"The compacted history applies on your next message, or on the next rebuild if the host restarts first.",
			);
			expect(consumePendingMaterialization(sessionId)).toBe(true);
			expect(consumeDeferredHistoryRefresh(sessionId)).toBe(true);
			expect(consumeDeferredMaterialization(sessionId)).toBe(true);
		} finally {
			closeQuietly(db);
		}
	});

	it("plans wrapup with the model's proven input floor", async () => {
		const db = createDb();
		try {
			const sessionId = "pi-wrapup-proven-input";
			updateSessionMeta(db, sessionId, { observedSafeInputTokens: 198_000 });
			recordPiProvenFloorModel(db, sessionId, "anthropic/claude", 198_000);
			const limits: Array<number | undefined> = [];
			await runPiWrapup(
				pi().api,
				deps(db, {
					runPiHistorianForWrapup: mock(async (args) => {
						limits.push(args.currentContextLimit);
						appendRange(
							db,
							sessionId,
							1,
							args.boundarySnapshot.eligibleEndOrdinal - 1,
						);
					}),
				}),
				ctx(sessionId, 8),
				sessionId,
				2,
			);
			expect(limits).toEqual([198_000]);
		} finally {
			consumePendingMaterialization("pi-wrapup-proven-input");
			closeQuietly(db);
		}
	});

	it("grants nothing when Pi wrapup succeeds without producing new compartments", async () => {
		const db = createDb();
		const sessionId = "pi-wrapup-already-covered";
		try {
			const runner = mock(async () => {});
			const appendEntry = mock(() => {
				// Another historian finishes after planning but before wrapup takes
				// its before-count. The command itself has nothing left to produce.
				const marker = getWrapupInProgressState(db, sessionId);
				if (!marker) throw new Error("Wrapup did not finish its initial plan");
				appendRange(db, sessionId, 1, marker.targetEligibleEndOrdinal - 1);
			});
			const result = await runPiWrapup(
				{ appendEntry } as never,
				deps(db, { runPiHistorianForWrapup: runner }),
				ctx(sessionId, 8),
				sessionId,
				2,
			);
			expect(appendEntry).toHaveBeenCalledTimes(1);
			expect(runner).not.toHaveBeenCalled();
			expect(consumePendingMaterialization(sessionId)).toBe(false);
			expect(result).toBe(
				"## Magic Wrapup\n\nWrapped up 0 messages into 0 compartments.",
			);
		} finally {
			consumePendingMaterialization(sessionId);
			closeQuietly(db);
		}
	});

	it.each([
		["unchanged input", null, "", true, false],
		[
			"same-length published edit",
			2,
			"message X alpha beta gamma delta",
			false,
			false,
		],
		[
			"different-length published edit",
			2,
			"longer replacement in published history",
			false,
			false,
		],
		["edit outside the requested range", 8, "edited live tail", true, false],
		[
			"edit to the first message of the summary",
			1,
			"Changed first message",
			false,
			false,
		],
		[
			"edit to the last message of the summary",
			2,
			"Changed last message",
			false,
			false,
		],
		[
			"same text at the same ordinal with a different id",
			4,
			null,
			false,
			false,
		],
		[
			"OMP rewrites unrendered tool output, thinking and image",
			null,
			"",
			true,
			true,
		],
	] as const)("real wrapup handles %s", async (_case, ordinal, replacement, publishes, rewritesOmpContent) => {
		const db = createDb();
		const sessionId = "pi-wrapup-publication-input";
		const entries = branch(8);
		const thinking = { type: "thinking", thinking: "old reasoning" };
		const image = { type: "image", mimeType: "image/png", data: "old image" };
		const resultPart = { type: "text", text: "old unrendered output" };
		const source = rewritesOmpContent
			? [
					{
						...entries[0],
						message: {
							role: "assistant",
							content: [
								{ type: "text", text: entries[0].message.content },
								thinking,
								{
									type: "toolCall",
									id: "read-call",
									name: "read",
									arguments: { path: "test.txt" },
								},
							],
						},
					},
					{
						type: "message",
						id: "read-result",
						message: {
							role: "toolResult",
							toolName: "read",
							toolCallId: "read-call",
							content: [resultPart],
						},
					},
					{
						...entries[1],
						message: {
							role: "user",
							content: [
								{ type: "text", text: entries[1].message.content },
								image,
							],
						},
					},
					...entries.slice(2),
				]
			: entries;
		const project = resolveProjectIdentity("/tmp/pi-wrapup");
		const readPublished = () => ({
			compartments: getCompartments(db, sessionId),
			memories: getMemoriesByProject(db, project),
			drops: getPendingOps(db, sessionId),
			marker: getPendingPiCompactionMarkerState(db, sessionId),
		});
		const run = mock(async (options: SubagentRunOptions) => {
			const end = Number(
				[...options.userMessage.matchAll(/Messages (\d+)-(\d+):/g)].at(-1)?.[2],
			);
			if (ordinal !== null) {
				const entry = entries[ordinal - 1];
				if (replacement === null) entry.id = "replacement-id";
				else entry.message.content = replacement;
			}
			if (rewritesOmpContent) {
				thinking.thinking = "cleared";
				image.data = "new image";
				resultPart.text = "new unrendered output";
			}
			return {
				ok: true as const,
				assistantText: `<compartment start="1" end="2" title="Pi wrapup head"><p1>Summarized the first two messages.</p1></compartment><compartment start="3" end="${end}" title="Pi wrapup tail"><p1>Summarized the remaining messages.</p1></compartment>\n<PROJECT_RULES>\n* [at_compartment=1 messages=1] Preserve the previously published history.\n</PROJECT_RULES>`,
				durationMs: 1,
			};
		});
		try {
			if (rewritesOmpContent) __setPiHarnessKindForTesting("omp");
			insertTag(db, sessionId, "m-1:p0", "message", 10, 1);
			const before = readPublished();
			const original =
				ordinal === null ? undefined : { ...entries[ordinal - 1].message };
			const originalId = ordinal === null ? undefined : entries[ordinal - 1].id;
			const attempts = publishes ? 1 : 3;
			for (let attempt = 1; attempt <= attempts; attempt++) {
				if (ordinal !== null && original && originalId) {
					entries[ordinal - 1].id = originalId;
					entries[ordinal - 1].message.content = original.content;
				}
				await runPiWrapup(
					pi().api,
					deps(db, {
						runner: {
							harness: rewritesOmpContent ? "omp" : "pi",
							run,
						} as SubagentRunner,
						runPiHistorianForWrapup: undefined,
						historianChunkTokens: 100_000,
						memoryEnabled: true,
						autoPromote: true,
					}),
					ctx(sessionId, source),
					sessionId,
					2,
				);
				expect(run).toHaveBeenCalledTimes(attempt);
				if (publishes) {
					expect(
						readPublished().compartments.map((item) => item.title),
					).toEqual(["Pi wrapup head", "Pi wrapup tail"]);
					expect(readPublished().marker?.ordinal).toBe(6);
					expect(readPublished().drops.map((op) => op.tagId)).toEqual([1]);
					expect(readPublished().memories.map((item) => item.content)).toEqual([
						"Preserve the previously published history.",
					]);
				} else {
					expect(readPublished()).toEqual(before);
					expect(getHistorianFailureState(db, sessionId).failureCount).toBe(
						attempt === 3 ? 1 : 0,
					);
					const drain = loadProtectedTailMeta(db, sessionId);
					expect(drain.protectedTailDrainTokens).toBe(0);
					if (attempt < 3) expect(drain.historianDrainFailureAt).toBe(0);
					else expect(drain.historianDrainFailureAt).toBeGreaterThan(0);
				}
			}
		} finally {
			if (rewritesOmpContent) __setPiHarnessKindForTesting(undefined);
			consumeDeferredHistoryRefresh(sessionId);
			consumeDeferredMaterialization(sessionId);
			consumePendingMaterialization(sessionId);
			closeQuietly(db);
		}
	});

	it.each([
		[8, 100_000, false, false],
		[24, 100, false, false],
		[24, 100, true, false],
		[24, 100, false, true],
	] as const)("persists tokens and covers the full target with the real Pi historian (%i messages, %i tokens, edit discarded summary: %s, another turn meanwhile: %s)", async (messageCount, historianChunkTokens, editDiscarded, otherTurn) => {
		const db = createDb();
		let endOtherTurn: (() => void) | undefined;
		try {
			const sessionId = `pi-wrapup-persisted-tokens-${messageCount}-${editDiscarded}-${otherTurn}`;
			const entries = branch(messageCount).map((entry, index) => ({
				...entry,
				message: {
					role: index % 2 === 0 ? "user" : "assistant",
					content: [{ type: "text", text: entry.message.content }],
				},
			}));
			let editedOrdinal: number | undefined;
			let nextChunkSawEdit = false;
			const commandCtx = ctx(sessionId, entries);
			const runner = {
				harness: "pi",
				run: mock(async (options: SubagentRunOptions) => {
					// A turn started meanwhile registers its own reader of the session.
					if (otherTurn)
						endOtherTurn ??= setRawMessageProvider(sessionId, {
							readMessages: () => readPiSessionMessages(commandCtx),
						});
					const model = options.model?.split("/") ?? [];
					recordChildInvocation({
						db,
						parentSessionId: options.accountingSessionId ?? "",
						harness: "pi",
						subagent: options.accountingSubagent ?? "historian",
						startedAt: Date.now(),
						status: "completed",
						tokens: { input: 900, output: 100, cacheRead: 200, cacheWrite: 10 },
						providerId: model[0] ?? null,
						modelId: model.slice(1).join("/") || null,
					});
					const ranges = [
						...options.userMessage.matchAll(/Messages (\d+)-(\d+):/g),
					];
					const range = ranges.at(-1);
					if (!range)
						throw new Error("historian prompt did not include a message range");
					const start = Number(range[1]);
					const end = Number(range[2]);
					if (editDiscarded && editedOrdinal === undefined) {
						editedOrdinal = end;
						entries[end - 1].message.content = [
							{ type: "text", text: "Rewritten provisional text." },
						];
					} else if (start === editedOrdinal) {
						nextChunkSawEdit = options.userMessage.includes(
							"Rewritten provisional text.",
						);
					}
					// Non-final chunks need lookahead so the runner can discard only the last compartment.
					const head =
						start < end
							? `<compartment start="${start}" end="${end - 1}" title="Pi wrapup"><p1>Summarized the eligible Pi history.</p1></compartment>`
							: "";
					return {
						ok: true as const,
						assistantText: `${head}<compartment start="${end}" end="${end}" title="Pi wrapup lookahead"><p1>Summarized the last message.</p1></compartment>`,
						durationMs: 1,
					};
				}),
			} as SubagentRunner;

			const result = await runPiWrapup(
				pi().api,
				deps(db, {
					runner,
					runPiHistorianForWrapup: undefined,
					historianChunkTokens,
				}),
				commandCtx,
				sessionId,
				2,
			);

			expect(result).toContain(`Wrapped up ${messageCount - 2} messages into`);
			expect(result).not.toContain("## Magic Wrapup — Partial");
			if (editDiscarded) expect(nextChunkSawEdit).toBe(true);
			expect(getLastCompartmentEndMessage(db, sessionId)).toBe(
				messageCount - 2,
			);
			expect(getPendingPiCompactionMarkerState(db, sessionId)?.ordinal).toBe(
				messageCount - 2,
			);
			expect(getWrapupInProgressState(db, sessionId)).toBeNull();
			endOtherTurn?.();
			expect(hasRawMessageProvider(sessionId)).toBe(false);
			const compartments = getCompartments(db, sessionId);
			expect(compartments[0].startMessage).toBe(1);
			for (let i = 1; i < compartments.length; i++) {
				expect(compartments[i].startMessage).toBe(
					compartments[i - 1].endMessage + 1,
				);
			}
			const rows = getSubagentInvocations(db, sessionId);
			if (messageCount === 8) expect(rows).toHaveLength(1);
			else expect(rows.length).toBeGreaterThan(1);
			expect(rows[0]).toMatchObject({
				harness: "pi",
				subagent: "historian",
				providerId: "test",
				modelId: "model",
				inputTokens: 900,
				outputTokens: 100,
				cacheReadTokens: 200,
				cacheWriteTokens: 10,
			});
		} finally {
			endOtherTurn?.();
			closeQuietly(db);
		}
	});

	it("counts only what this wrapup added to earlier summaries", async () => {
		const db = createDb();
		try {
			const sessionId = "pi-wrapup-count-after-summary";
			appendRange(db, sessionId, 1, 6);
			const result = await runPiWrapup(
				pi().api,
				deps(db),
				ctx(sessionId, 10),
				sessionId,
				2,
			);
			expect(getLastCompartmentEndMessage(db, sessionId)).toBe(8);
			expect(result).toContain("Wrapped up 2 messages into 1 compartments.");
		} finally {
			closeQuietly(db);
		}
	});

	it("reports a partial result when the session got shorter meanwhile", async () => {
		const db = createDb();
		try {
			const sessionId = "pi-wrapup-shorter-session";
			const entries = branch(24);
			const historian = deps(db).runPiHistorianForWrapup;
			const result = await runPiWrapup(
				pi().api,
				deps(db, {
					runPiHistorianForWrapup: mock(async (args) => {
						await historian?.(args);
						entries.length = 5;
					}),
				}),
				ctx(sessionId, entries),
				sessionId,
				2,
			);
			expect(result).toContain("## Magic Wrapup — Partial");
			expect(result).toContain("fewer messages than when wrapup started");
		} finally {
			closeQuietly(db);
		}
	});

	describe("native compaction marker under an ordinal offset", () => {
		// The branch walk lost OFFSET ordinals in front of the stored history:
		// the newest stored compartment ends on branch message m-4, stored at
		// OFFSET + 4. Wrapup publishes in the stored numbering, so the marker's
		// first kept entry is the branch message after the wrapped range.
		const OFFSET = 62_732;
		const MESSAGES = 12;

		function offsetBranch() {
			return branch(MESSAGES).map((entry, index) => ({
				...entry,
				message: {
					role: index % 2 === 0 ? "user" : "assistant",
					content: [{ type: "text", text: entry.message.content }],
				},
			}));
		}

		function seedShiftedHistory(db: Database, sessionId: string): void {
			appendCompartments(db, sessionId, [
				{
					sequence: 0,
					startMessage: 1,
					endMessage: OFFSET + 4,
					startMessageId: "lost-1",
					endMessageId: "m-4",
					title: "Older work",
					content: "Older work.",
				},
			]);
		}

		function wrapupRunner(onRun?: () => void): SubagentRunner {
			return {
				harness: "pi",
				run: mock(async (options: SubagentRunOptions) => {
					onRun?.();
					const range = [
						...options.userMessage.matchAll(/Messages (\d+)-(\d+):/g),
					].at(-1);
					if (!range)
						throw new Error("historian prompt did not include a message range");
					const start = Number(range[1]);
					const end = Number(range[2]);
					const head =
						start < end
							? `<compartment start="${start}" end="${end - 1}" title="Pi wrapup"><p1>Summarized.</p1></compartment>`
							: "";
					return {
						ok: true as const,
						assistantText: `${head}<compartment start="${end}" end="${end}" title="Pi wrapup lookahead"><p1>Summarized the last message.</p1></compartment>`,
						durationMs: 1,
					};
				}),
			} as SubagentRunner;
		}

		it("advances the marker to the branch entry after the wrapped range", async () => {
			const db = createDb();
			try {
				const sessionId = "pi-wrapup-offset-marker";
				seedShiftedHistory(db, sessionId);
				const result = await runPiWrapup(
					pi().api,
					deps(db, {
						runner: wrapupRunner(),
						runPiHistorianForWrapup: undefined,
						historianChunkTokens: 100_000,
					}),
					ctx(sessionId, offsetBranch()),
					sessionId,
					2,
				);

				expect(result).toContain("## Magic Wrapup");
				// Wrapped through branch message m-10, i.e. stored OFFSET + 10.
				expect(getLastCompartmentEndMessage(db, sessionId)).toBe(OFFSET + 10);
				expect(getPendingPiCompactionMarkerState(db, sessionId)).toMatchObject({
					ordinal: OFFSET + 10,
					endMessageId: "m-10",
					firstKeptEntryId: "m-11",
				});
			} finally {
				closeQuietly(db);
			}
		});

		it.each([
			false,
			true,
		])("rechecks the covered input separately from the missing first kept entry (%s)", async (losesCoveredMessages) => {
			const db = createDb();
			try {
				const sessionId = "pi-wrapup-offset-marker-empty";
				seedShiftedHistory(db, sessionId);
				const entries = offsetBranch();
				let modelReturned = false;
				const context = ctx(sessionId, entries) as unknown as {
					sessionManager: { getBranch: () => unknown[] };
				};
				context.sessionManager.getBranch = () =>
					modelReturned
						? entries.slice(0, losesCoveredMessages ? 0 : 10)
						: entries;
				const result = await runPiWrapup(
					pi().api,
					deps(db, {
						runner: wrapupRunner(() => {
							modelReturned = true;
						}),
						runPiHistorianForWrapup: undefined,
						historianChunkTokens: 100_000,
					}),
					context as never,
					sessionId,
					2,
				);

				expect(result).toContain("## Magic Wrapup");
				if (losesCoveredMessages) {
					expect(getLastCompartmentEndMessage(db, sessionId)).toBe(OFFSET + 4);
					expect(getPendingPiCompactionMarkerState(db, sessionId)).toBeNull();
					return;
				}
				expect(getLastCompartmentEndMessage(db, sessionId)).toBe(OFFSET + 10);
				expect(getPendingPiCompactionMarkerState(db, sessionId)).toMatchObject({
					ordinal: OFFSET + 10,
					firstKeptEntryId: null,
				});
			} finally {
				closeQuietly(db);
			}
		});
	});

	it("passes the active session model as host context to the wrapup historian", async () => {
		const db = createDb();
		try {
			const sessionId = "pi-wrapup-session-model";
			const runPiHistorianForWrapup = mock(async (args) => {
				appendRange(db, sessionId, 1, 3);
				args.onPublished?.();
			});

			await runPiWrapup(
				pi().api,
				deps(db, { runPiHistorianForWrapup }),
				ctx(sessionId, 8),
				sessionId,
				2,
			);

			expect(runPiHistorianForWrapup).toHaveBeenCalledWith(
				expect.objectContaining({ fallbackModelId: "anthropic/claude" }),
			);
		} finally {
			closeQuietly(db);
		}
	});

	it("aborts when wrapup marker ownership is lost and leaves the foreign marker", async () => {
		const db = createDb();
		try {
			const sessionId = "pi-ownership-lost";
			let calls = 0;
			const result = await runPiWrapup(
				pi().api,
				deps(db, {
					runPiHistorianForWrapup: mock(async (args) => {
						calls += 1;
						appendRange(db, sessionId, 1, 3);
						args.onPublished?.();
						const state = getWrapupInProgressState(db, sessionId);
						expect(state).not.toBeNull();
						db.prepare(
							"UPDATE session_meta SET wrapup_in_progress_state = ? WHERE session_id = ?",
						).run(
							JSON.stringify({
								...state,
								holderId: "foreign-holder",
								updatedAt: Date.now(),
								expiresAt: Date.now() + 60_000,
							}),
							sessionId,
						);
					}),
				}),
				ctx(sessionId, 10),
				sessionId,
				2,
			);

			expect(result).toContain("## Magic Wrapup — Partial");
			expect(result).toContain(
				"another process took over this session's wrapup",
			);
			expect(calls).toBe(1);
			expect(getWrapupInProgressState(db, sessionId)?.holderId).toBe(
				"foreign-holder",
			);
		} finally {
			closeQuietly(db);
		}
	});

	it("leaves the pending Pi marker queued until the next consuming context pass", async () => {
		const db = createDb();
		try {
			const sessionId = "pi-marker-pending";
			const result = await runPiWrapup(
				pi().api,
				deps(db, {
					runPiHistorianForWrapup: mock(async (args) => {
						const start = getLastCompartmentEndMessage(db, sessionId) + 1;
						const end = Math.min(
							args.boundarySnapshot.eligibleEndOrdinal - 1,
							start + 2,
						);
						appendRange(db, sessionId, start, end);
						setPendingPiCompactionMarkerState(db, sessionId, {
							firstKeptEntryId: `m-${end + 1}`,
							endMessageId: `m-${end}`,
							ordinal: end,
							tokensBefore: 123 + end,
							summary: `pending marker ${end}`,
							publishedAt: Date.now(),
						});
						args.onPublished?.();
					}),
				}),
				ctx(sessionId, 8),
				sessionId,
				2,
			);

			expect(result).toContain("## Magic Wrapup");
			expect(result).not.toContain("## Magic Wrapup — Partial");
			expect(getLastCompartmentEndMessage(db, sessionId)).toBe(6);
			expect(getPendingPiCompactionMarkerState(db, sessionId)).toEqual(
				expect.objectContaining({ ordinal: 6, endMessageId: "m-6" }),
			);
			expect(consumeDeferredHistoryRefresh(sessionId)).toBe(true);
			expect(consumeDeferredMaterialization(sessionId)).toBe(true);
		} finally {
			closeQuietly(db);
		}
	});

	it("reports partial when a fenced boundary has no runnable wrapup window", async () => {
		const db = createDb();
		try {
			const sessionId = "pi-wrapup-fenced-zero-progress";
			recordOverflowDetected(db, sessionId, 20, "anthropic/claude");
			const result = await runPiWrapup(
				pi().api,
				deps(db),
				ctx(sessionId, fencedToolArcBranch()),
				sessionId,
				3,
			);

			expect(result).toContain("## Magic Wrapup — Partial");
			expect(result).toContain("No runnable wrapup boundary");
			expect(result).toContain("Run /ctx-wrapup again");
			expect(getLastCompartmentEndMessage(db, sessionId)).toBe(-1);
			expect(getOverflowState(db, sessionId).needsEmergencyRecovery).toBe(true);
		} finally {
			closeQuietly(db);
		}
	});
});

beforeEach(async () => {
	await observeProducerModelsForTest(["test/model"]);
});
afterEach(clearProducerModelObservations);
