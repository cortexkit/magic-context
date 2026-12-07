import { afterEach, beforeEach, expect, it, mock, spyOn } from "bun:test";
import {
	appendCompartments,
	getCompartments,
} from "@magic-context/core/features/magic-context/compartment-storage";
import {
	getHistorianFailureState,
	updateSessionMeta,
} from "@magic-context/core/features/magic-context/storage";
import {
	getOverflowState,
	getPendingPiCompactionMarkerState,
	resetEmergencyRecoveryRegistryForTest,
} from "@magic-context/core/features/magic-context/storage-meta-persisted";
import {
	_resetHarnessForTesting,
	setHarness,
} from "@magic-context/core/shared/harness";
import * as logger from "@magic-context/core/shared/logger";
import type { SubagentRunner } from "@magic-context/core/shared/subagent-runner";
import { createTestTempDir } from "@magic-context/core/shared/test-temp-dir";
import {
	__test,
	abortInFlightHistorians,
	awaitInFlightHistorians,
	clearContextHandlerSession,
	registerPiContextHandler,
} from "./context-handler";
import { PI_CONTEXT_BUDGET } from "./pi-context-budget";
import * as historian from "./pi-historian-runner";
import { handlePiProviderFailure } from "./provider-error-recovery-pi";
import {
	convertEntriesToRawMessages,
	SYNTH_USER_ID_PREFIX,
} from "./read-session-pi";
import {
	assistantMessage,
	assistantToolCall,
	createFakePi,
	createTestDb,
	fakeContext,
	toolResultMessage,
	userMessage,
} from "./test-utils.test";

const sessionId = "pi-refused-historian-start";
const model = { provider: "mock", id: "mock", contextWindow: 100_000 };
const stillSummarizing = "Magic Context is still summarizing older history";

beforeEach(() => {
	_resetHarnessForTesting();
	setHarness("pi");
});
afterEach(_resetHarnessForTesting);

function denseRecord(seed: number) {
	let state = seed;
	return Array.from({ length: 3_000 }, () => {
		state = (Math.imul(state, 1_103_515_245) + 12_345) >>> 0;
		return state.toString(36);
	}).join(" ");
}

type BranchChange = "edit" | "move" | "move-result" | "switch";

function fixture(
	options: {
		realPublisher?: boolean;
		headless?: boolean;
		harness?: "pi" | "omp";
		toolResultTail?: boolean;
		abortResult?: boolean;
	} = {},
) {
	const db = createTestDb();
	if (options.harness === "omp") {
		_resetHarnessForTesting();
		setHarness("omp");
	}
	const project = createTestTempDir(
		"pi-historian-publication-",
		crypto.randomUUID(),
	);
	updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });
	const fake = createFakePi();
	const tool = {
		name: "read",
		description: "Read a file",
		parameters: { type: "object" },
	};
	const producerStarted = Promise.withResolvers<void>();
	const publish = Promise.withResolvers<void>();
	let chunkEnd = 0;
	const produce = mock(
		async (args: { userMessage?: string; signal?: AbortSignal }) => {
			const match = /Messages (\d+)-(\d+):/.exec(args.userMessage ?? "");
			if (!match) throw new Error("historian did not receive a chunk");
			const [, start, end] = match;
			chunkEnd = Number(end);
			producerStarted.resolve();
			await publish.promise;
			if (options.abortResult && args.signal?.aborted) {
				return {
					ok: false as const,
					reason: "abort" as const,
					error: "pi subagent aborted by caller",
					durationMs: 1,
				};
			}
			return {
				ok: true as const,
				assistantText: `<compartment start="${start}" end="${end}" title="Records reviewed"><p1>Compared the historical records and preserved the recent turns.</p1></compartment>`,
				durationMs: 1,
			};
		},
	);
	registerPiContextHandler(
		{
			...fake.pi,
			appendEntry: () => undefined,
			getAllTools: () => [tool],
		} as never,
		{
			db,
			protectedTags: 0,
			protectedTokens: 6_000,
			protectedTools: { read: 1 },
			scheduler: { executeThresholdPercentage: 65 },
			injection: {
				memoryEnabled: false,
				injectDocs: false,
				injectionBudgetTokens: 2_000,
			},
			historian: {
				runner: (options.realPublisher
					? { harness: "pi", run: produce }
					: {}) as SubagentRunner,
				model: "mock/mock",
				historianChunkTokens: 30_000,
				historianContextLimit: 100_000,
				executeThresholdPercentage: 65,
				protectedTags: 0,
			},
		},
	);
	const handler = fake.handlers.get("context");
	if (!handler) throw new Error("missing context handler");
	const opening = [
		userMessage("Review the records", 1),
		assistantMessage("Ready", 2),
	];
	const older = Array.from({ length: 10 }, (_, i) =>
		i % 2
			? assistantMessage(denseRecord(i + 1), i + 3)
			: userMessage(denseRecord(i + 1), i + 3),
	);
	const tail = [
		userMessage("Look up one detail", 13),
		assistantToolCall("read-live", "read", { path: "detail.txt" }, 14),
		{
			...toolResultMessage("read-live", "detail", 15),
			toolName: "read",
		} as ReturnType<typeof toolResultMessage>,
		userMessage("Continue with the records", 16),
	];
	if (options.toolResultTail) {
		const calls = tail[1] as { content: unknown[] };
		calls.content.push({
			type: "toolCall",
			id: "second",
			name: "read",
			arguments: { path: "other.txt" },
		});
		tail[3] = {
			...toolResultMessage("second", "another result ".repeat(4_000), 16),
			toolName: "read",
		} as ReturnType<typeof toolResultMessage>;
	}
	const log = spyOn(logger, "sessionLog");
	const start = Promise.withResolvers<void>();
	const invoke = mock(() => start.promise);
	const restoreYield = __test.setHistorianStartYieldForTests(invoke);
	const runner = spyOn(historian, "runPiHistorian");
	if (!options.realPublisher)
		runner.mockImplementation(async (args) => {
			if (getCompartments(db, sessionId).length > 0) return;
			producerStarted.resolve();
			await publish.promise;
			// Stub only the summary production; store a real compartment and run the
			// publication callback so the next transform consumes the published compartment.
			appendCompartments(db, sessionId, [
				{
					sequence: 0,
					startMessage: 1,
					endMessage: 12,
					startMessageId: "entry-1",
					endMessageId: "entry-12",
					title: "Records reviewed",
					content: "The old records were reviewed.",
					p1: "The old records were reviewed.",
				},
			]);
			args.onPublished?.();
		});
	let changeBranch: ((change: BranchChange) => void) | undefined;
	const pass = async (input = [...opening, ...older, ...tail]) => {
		const messages = structuredClone(input);
		const ids = messages.map((message) => `entry-${message.timestamp}`);
		const base = fakeContext(sessionId, project.dir, ids, messages);
		let branch = base.sessionManager.getBranch().map((entry, i) => ({
			...entry,
			parentId: i ? ids[i - 1] : null,
		}));
		let currentSession = sessionId;
		changeBranch = (change) => {
			if (change === "switch") {
				currentSession = "incoming-session";
				const endMessage = convertEntriesToRawMessages(branch)[chunkEnd - 1];
				const endId = endMessage?.id.replace(SYNTH_USER_ID_PREFIX, "");
				const common = branch.findIndex((entry) => entry.id === endId);
				if (common < 0 || !endId) throw new Error("missing captured chunk end");
				branch = [
					...branch.slice(0, common + 1),
					{
						type: "message",
						id: "incoming-only-prompt",
						parentId: endId,
						message: userMessage("Work in the incoming branch", 30),
					},
				];
			}
			if (change === "move") branch = branch.slice(0, 1);
			if (change === "move-result") {
				const before = convertEntriesToRawMessages(branch).at(-1);
				branch = branch.slice(0, -1);
				const after = convertEntriesToRawMessages(branch).at(-1);
				expect(before?.parts).toHaveLength(2);
				expect(after?.parts).toHaveLength(1);
				expect(after?.id).toBe(before?.id);
				expect(after?.ordinal).toBe(before?.ordinal);
				expect(chunkEnd).toBeLessThan(after?.ordinal ?? 0);
			}
			if (change === "edit") {
				branch = branch.map((entry, i) =>
					i === 0
						? { ...entry, message: userMessage("Different request", 1) }
						: entry,
				);
			}
		};
		const controller = new AbortController();
		const notices: string[] = [];
		const result = (await handler(
			{ messages } as never,
			{
				...base,
				hasUI: !options.headless,
				model,
				signal: controller.signal,
				abort: () => controller.abort(),
				ui: { notify: (text: string) => notices.push(text) },
				sessionManager: {
					...base.sessionManager,
					getSessionId: () => currentSession,
					getBranch: () => branch,
					getLeafId: () => branch.at(-1)?.id,
					getEntry: (id: string) => branch.find((entry) => entry.id === id),
				},
				getSystemPrompt: () => "Answer helpfully.",
				getContextUsage: () => ({
					tokens: options.headless === false ? 78_000 : 10_000,
					percent: options.headless === false ? 78 : 10,
					contextWindow: model.contextWindow,
				}),
			} as never,
		)) as { messages: unknown[] };
		return { result, notices, aborted: controller.signal.aborted };
	};
	return {
		db,
		invoke,
		start,
		producerStarted,
		publish,
		produce,
		runner,
		pass,
		async startPublication() {
			await pass();
			expect(invoke).toHaveBeenCalledTimes(1);
			const finished = awaitInFlightHistorians(sessionId);
			start.resolve();
			const outcome = await Promise.race([
				producerStarted.promise.then(() => "model started"),
				finished.then(() =>
					log.mock.calls
						.map(([, line]) => line)
						.filter((line) => String(line).startsWith("historian")),
				),
			]);
			expect(outcome).toBe("model started");
			return { finished };
		},
		latestRun() {
			return db
				.prepare(
					"SELECT status, failure_reason FROM historian_runs WHERE session_id = ? ORDER BY id DESC LIMIT 1",
				)
				.get(sessionId);
		},
		changeBranch(change: BranchChange) {
			if (!changeBranch) throw new Error("no live branch");
			changeBranch(change);
		},
		log,
		async arm() {
			expect((await pass(opening)).aborted).toBe(false);
			expect(
				handlePiProviderFailure({
					db,
					sessionId,
					message: {
						role: "assistant",
						provider: model.provider,
						model: model.id,
						errorMessage:
							"This model's maximum context length is 100000 tokens. However, you requested 110000 tokens. Please reduce the length of the messages.",
					},
				}).kind,
			).toBe("overflow");
		},
		async close() {
			abortInFlightHistorians(sessionId);
			start.resolve();
			publish.resolve();
			await awaitInFlightHistorians(sessionId);
			runner.mockRestore();
			log.mockRestore();
			restoreYield();
			clearContextHandlerSession(sessionId);
			resetEmergencyRecoveryRegistryForTest();
			db.close();
			project.cleanup();
		},
	};
}

it("a refused text recovery pass does not cancel its registered historian start", async () => {
	const f = fixture();
	try {
		await f.arm();
		const first = await f.pass();
		expect(first.aborted).toBe(true);
		expect(first.notices.join("\n")).toContain(stillSummarizing);
		expect(f.invoke).toHaveBeenCalledTimes(1);
		expect(f.runner).not.toHaveBeenCalled();
		const finished = awaitInFlightHistorians(sessionId);
		f.start.resolve();
		const outcome = await Promise.race([
			f.producerStarted.promise.then(() => "started"),
			finished.then(
				() =>
					f.log.mock.calls.find(([, line]) =>
						String(line).startsWith("pi historian run failed:"),
					)?.[1] ?? "finished without a start",
			),
		]);
		expect(outcome).toBe("started");

		const second = await f.pass();
		expect(second.aborted).toBe(true);
		expect(second.notices.join("\n")).toContain(stillSummarizing);
		expect(f.invoke).toHaveBeenCalledTimes(1);
		expect(f.runner).toHaveBeenCalledTimes(1);

		f.publish.resolve();
		await finished;
		expect(getCompartments(f.db, sessionId)).toHaveLength(1);
		expect(getOverflowState(f.db, sessionId).needsEmergencyRecovery).toBe(
			false,
		);
		const next = await f.pass();
		expect(next.aborted).toBe(false);
		expect(JSON.stringify(next.result.messages)).not.toContain(denseRecord(1));
	} finally {
		await f.close();
	}
});

for (const [label, stop] of [
	["closing a session", abortInFlightHistorians],
	["clearing its context", clearContextHandlerSession],
] as const) {
	it(`${label} still cancels a registered historian before it starts`, async () => {
		const f = fixture();
		try {
			await f.arm();
			const first = await f.pass();
			expect(first.notices.join("\n")).toContain(stillSummarizing);
			expect(f.invoke).toHaveBeenCalledTimes(1);
			stop(sessionId);
			f.start.resolve();
			const outcome = await Promise.race([
				f.producerStarted.promise.then(() => "started"),
				awaitInFlightHistorians(sessionId).then(
					() => "settled without starting",
				),
			]);
			expect(outcome).toBe("settled without starting");
			expect(getCompartments(f.db, sessionId)).toHaveLength(0);
		} finally {
			await f.close();
		}
	});
}

it("a registered historian does not start after the work cutoff", async () => {
	const f = fixture();
	try {
		await f.arm();
		const first = await f.pass();
		expect(first.notices.join("\n")).toContain(stillSummarizing);
		expect(f.invoke).toHaveBeenCalledTimes(1);
		const clock = spyOn(performance, "now").mockReturnValue(
			performance.now() + PI_CONTEXT_BUDGET.workMs,
		);
		try {
			f.start.resolve();
			const outcome = await Promise.race([
				f.producerStarted.promise.then(() => "started"),
				awaitInFlightHistorians(sessionId).then(
					() => "settled without starting",
				),
			]);
			expect(outcome).toBe("settled without starting");
		} finally {
			clock.mockRestore();
		}
	} finally {
		await f.close();
	}
});

const publicationCases = [
	"edit",
	"move",
	"move-result",
	"unchanged",
	"shutdown",
	"switch",
] as const;
for (const harness of ["pi", "omp"] as const) {
	for (const headless of [false, true]) {
		const path = headless ? "headless recovery" : "automatic historian";
		for (const change of publicationCases) {
			if (change === "switch" && harness !== "omp") continue;
			it(`${harness} ${path} checks the live publication branch after ${change}`, async () => {
				const f = fixture({
					realPublisher: true,
					headless,
					harness,
					toolResultTail: change === "move-result",
				});
				try {
					if (headless) await f.arm();
					const { finished } = await f.startPublication();
					if (change === "shutdown") abortInFlightHistorians(sessionId);
					else if (change !== "unchanged") f.changeBranch(change);
					f.publish.resolve();
					await finished;
					const published = getCompartments(f.db, sessionId);
					const run = f.latestRun();
					if (change === "unchanged" || change === "move-result") {
						expect(published).toHaveLength(1);
						expect(run).toEqual({ status: "success", failure_reason: null });
					} else {
						const marker = getPendingPiCompactionMarkerState(f.db, sessionId);
						expect({
							compartments: published.length,
							marker: marker?.firstKeptEntryId ?? null,
						}).toEqual({ compartments: 0, marker: null });
						expect(run).toEqual({
							status: "noop",
							failure_reason:
								change === "switch" || change === "shutdown"
									? "live publication branch unavailable"
									: "Raw history changed while the historian was running.",
						});
					}
				} finally {
					await f.close();
				}
			});
		}
	}
}

it("does not publish when tree navigation removes the stored summary anchor", async () => {
	const f = fixture({ realPublisher: true, headless: false });
	try {
		appendCompartments(f.db, sessionId, [
			{
				sequence: 0,
				startMessage: 1,
				endMessage: 2,
				startMessageId: "entry-1",
				endMessageId: "entry-2",
				title: "Opening exchange",
				content: "The assistant agreed to review the records.",
				p1: "The assistant agreed to review the records.",
			},
		]);
		const existing = getCompartments(f.db, sessionId);
		const { finished } = await f.startPublication();
		f.changeBranch("move");
		f.publish.resolve();
		await finished;
		expect(getCompartments(f.db, sessionId)).toEqual(existing);
		expect(getPendingPiCompactionMarkerState(f.db, sessionId)).toBeNull();
		expect(f.latestRun()).toEqual({
			status: "noop",
			failure_reason: "live publication branch unavailable",
		});
	} finally {
		await f.close();
	}
});

it("does not count a historian failure when the producer returns abort during shutdown", async () => {
	const f = fixture({
		realPublisher: true,
		headless: false,
		abortResult: true,
	});
	try {
		const { finished } = await f.startPublication();
		const before = getHistorianFailureState(f.db, sessionId).failureCount;
		abortInFlightHistorians(sessionId);
		f.publish.resolve();
		await finished;
		expect(await f.produce.mock.results[0]?.value).toMatchObject({
			ok: false,
			reason: "abort",
		});
		expect(getHistorianFailureState(f.db, sessionId).failureCount).toBe(before);
		expect(f.latestRun()).toEqual({
			status: "noop",
			failure_reason: "live publication branch unavailable",
		});
		expect(getCompartments(f.db, sessionId)).toEqual([]);
	} finally {
		await f.close();
	}
});
