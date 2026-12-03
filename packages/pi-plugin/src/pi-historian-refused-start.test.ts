import { afterEach, beforeEach, expect, it, mock, spyOn } from "bun:test";
import {
	appendCompartments,
	getCompartments,
} from "@magic-context/core/features/magic-context/compartment-storage";
import { updateSessionMeta } from "@magic-context/core/features/magic-context/storage";
import {
	getOverflowState,
	resetEmergencyRecoveryRegistryForTest,
} from "@magic-context/core/features/magic-context/storage-meta-persisted";
import {
	_resetHarnessForTesting,
	setHarness,
} from "@magic-context/core/shared/harness";
import * as logger from "@magic-context/core/shared/logger";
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

function fixture() {
	const db = createTestDb();
	updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });
	const fake = createFakePi();
	const tool = {
		name: "read",
		description: "Read a file",
		parameters: { type: "object" },
	};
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
				runner: {} as never,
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
	const log = spyOn(logger, "sessionLog");
	const start = Promise.withResolvers<void>();
	const invoke = mock(() => start.promise);
	const restoreYield = __test.setHistorianStartYieldForTests(invoke);
	const producerStarted = Promise.withResolvers<void>();
	const publish = Promise.withResolvers<void>();
	const runner = spyOn(historian, "runPiHistorian").mockImplementation(
		async (args) => {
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
		},
	);
	const pass = async (input = [...opening, ...older, ...tail]) => {
		const messages = structuredClone(input);
		const ids = messages.map((message) => `entry-${message.timestamp}`);
		const base = fakeContext(sessionId, process.cwd(), ids, messages);
		const branch = base.sessionManager.getBranch().map((entry, i) => ({
			...entry,
			parentId: i ? ids[i - 1] : null,
		}));
		const controller = new AbortController();
		const notices: string[] = [];
		const result = (await handler(
			{ messages } as never,
			{
				...base,
				model,
				signal: controller.signal,
				abort: () => controller.abort(),
				ui: { notify: (text: string) => notices.push(text) },
				sessionManager: {
					...base.sessionManager,
					getBranch: () => branch,
					getLeafId: () => branch.at(-1)?.id,
					getEntry: (id: string) => branch.find((entry) => entry.id === id),
				},
				getSystemPrompt: () => "Answer helpfully.",
				getContextUsage: () => ({
					tokens: 10_000,
					percent: 10,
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
		runner,
		pass,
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
