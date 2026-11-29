import { expect, mock, spyOn, test } from "bun:test";
import {
	sessionDecisionCalibration,
	sessionHygieneUnitsVersion,
} from "@magic-context/core/features/magic-context/session-decision-calibration";
import {
	getChannel1NudgeState,
	getChannel2NudgeState,
	getLastNudgeUndropped,
	getSessionWorkMetrics,
	getTagsBySession,
	markChannel1PostReduceGracePending,
	queuePendingOp,
	setChannel2NudgeState,
	setLastNudgeUndropped,
	setSessionWorkMetrics,
} from "@magic-context/core/features/magic-context/storage";
import * as workMetrics from "@magic-context/core/features/magic-context/work-metrics";
import * as channel2Cycle from "@magic-context/core/hooks/magic-context/channel2-cycle";
import { CHANNEL1_FLOOR_TOKENS } from "@magic-context/core/hooks/magic-context/ctx-reduce-nudge";
import { getInMemorySlot } from "@magic-context/core/hooks/magic-context/lkg-slot";
import * as logger from "@magic-context/core/shared/logger";
import {
	clearContextHandlerSession,
	registerPiContextHandler,
	signalPiPendingMaterialization,
} from "./context-handler";
import { setPiTransformTimingObserver } from "./context-perf-hooks";
import {
	getPiChannel1Baseline,
	maybeDeliverChannel2Pi,
	setPiChannel1Baseline,
} from "./ctx-reduce-nudge-pi";
import { __setPiHarnessKindForTesting } from "./pi-harness-kind";
import { readPiCommittedServedNumbers } from "./pi-served-identities";
import * as hygiene from "./tail-hygiene-walk-pi";
import {
	assistantMessage,
	assistantToolCall,
	createFakePi,
	createTestDb,
	fakeContext,
	type PiMessage,
	toolResultMessage,
	userMessage,
} from "./test-utils.test";

function prose(count: number) {
	return Array.from({ length: count }, (_, index) =>
		index % 2 === 0
			? userMessage(`Request ${index}`, index + 1)
			: assistantMessage(`Answer ${index}`, index + 1),
	);
}

type Timing = "fast" | "entry" | "after-accounting" | "walking";
const metricsSentinel = { newWorkTokens: 987, totalInputTokens: 1234 };
const skipLog = /^channelNudgeAccounting (?:skipped|abandoned):/;

function captureSequence(sessionId: string): number {
	const sequence = getInMemorySlot(sessionId)?.captureSequence;
	if (sequence === undefined) throw new Error("missing LKG capture sequence");
	return sequence;
}

function reclaimableToolHistory() {
	return [
		userMessage("start", 1),
		...Array.from({ length: 5 }, (_, index) => [
			assistantToolCall(`call-${index}`, "read", {}, 2 + index * 2),
			toolResultMessage(
				`call-${index}`,
				index === 0 ? "saved output ".repeat(50_000) : `newer output ${index}`,
				3 + index * 2,
			),
		]).flat(),
		userMessage("continue", 12),
	];
}

function fixture(sessionId: string) {
	const db = createTestDb();
	let now = 0;
	const clock = spyOn(performance, "now").mockImplementation(() => now);
	const log = spyOn(logger, "sessionLog");
	const metrics = spyOn(workMetrics, "computePiWorkMetrics");
	const originalRefresh = hygiene.refreshPiTailHygieneBaseline;
	const refresh = spyOn(hygiene, "refreshPiTailHygieneBaseline");
	const fake = createFakePi();
	const abort = mock(() => undefined);
	__setPiHarnessKindForTesting("omp");
	registerPiContextHandler(fake.pi as never, { db, protectedTags: 0 });
	const handler = fake.handlers.get("context");
	if (!handler) throw new Error("context handler missing");
	async function serve(
		input: PiMessage[],
		timing: Timing = "fast",
		beforeFit?: () => void,
	) {
		now = 0;
		const messages = structuredClone(input);
		const ctx = {
			...fakeContext(
				sessionId,
				process.cwd(),
				messages.map((_, index) => `entry-${index}`),
				messages,
			),
			abort,
			getContextUsage: () => ({
				tokens: 0,
				percent: 0,
				contextWindow: 400_000,
			}),
		};
		const restoreTiming = setPiTransformTimingObserver(({ stage }) => {
			if (stage === "fitAdmissionSelection") {
				beforeFit?.();
				if (timing === "entry") now = 22_000;
				if (timing === "walking") now = 20_000;
			}
			if (stage === "channelNudgeAccounting" && timing === "after-accounting")
				now = 21_000;
		});
		try {
			const served = (await handler({ messages } as never, ctx as never)) as {
				messages: unknown[];
			};
			expect(abort).not.toHaveBeenCalled();
			const bytes = JSON.stringify(served.messages);
			expect(getInMemorySlot(sessionId)?.jsonPrefix).toBe(bytes);
			expect(
				readPiCommittedServedNumbers(db, sessionId).length,
			).toBeGreaterThan(0);
			return bytes;
		} finally {
			restoreTiming();
		}
	}
	return {
		db,
		serve,
		refresh,
		originalRefresh,
		metrics,
		advance: (elapsed: number) => {
			now = elapsed;
		},
		messagesLogged: () =>
			log.mock.calls
				.filter(([id]) => id === sessionId)
				.map(([, message]) => message),
		clean: () => {
			clock.mockRestore();
			metrics.mockRestore();
			refresh.mockRestore();
			log.mockRestore();
			clearContextHandlerSession(sessionId);
			__setPiHarnessKindForTesting(undefined);
			db.close();
		},
	};
}

test("22s final request skips accounting and metrics but publishes the same bytes as a fast pass", async () => {
	const sessionId = "pi-accounting-late-entry";
	const f = fixture(sessionId);
	const input = prose(3);
	try {
		await f.serve(input);
		markChannel1PostReduceGracePending(f.db, sessionId);
		setChannel2NudgeState(f.db, sessionId, "pending");
		setSessionWorkMetrics(
			f.db,
			sessionId,
			metricsSentinel.newWorkTokens,
			metricsSentinel.totalInputTokens,
		);
		const fast = await f.serve(input);
		const measured = getPiChannel1Baseline(sessionId);
		expect(measured).toMatchObject({
			evaluable: true,
			generationInvalidated: false,
		});
		expect(
			getChannel1NudgeState(f.db, sessionId).postReduceGraceBaselineU,
		).toBe(0);
		expect(getChannel2NudgeState(f.db, sessionId)).toBe("");
		expect(f.refresh).toHaveBeenCalledTimes(2);
		expect(f.metrics).toHaveBeenCalledTimes(2);
		expect(getSessionWorkMetrics(f.db, sessionId)).toEqual({
			newWorkTokens: 0,
			totalInputTokens: 0,
		});
		expect(f.messagesLogged().filter((line) => skipLog.test(line))).toEqual([]);

		markChannel1PostReduceGracePending(f.db, sessionId);
		setChannel2NudgeState(f.db, sessionId, "pending");
		setSessionWorkMetrics(
			f.db,
			sessionId,
			metricsSentinel.newWorkTokens,
			metricsSentinel.totalInputTokens,
		);
		const beforeCapture = captureSequence(sessionId);
		expect(await f.serve(input, "entry")).toBe(fast);
		expect(captureSequence(sessionId)).toBeGreaterThan(beforeCapture);
		expect(f.refresh).toHaveBeenCalledTimes(2);
		expect(f.metrics).toHaveBeenCalledTimes(2);
		expect(getSessionWorkMetrics(f.db, sessionId)).toEqual(metricsSentinel);
		expect(getChannel1NudgeState(f.db, sessionId).postReduceGracePending).toBe(
			true,
		);
		expect(getChannel2NudgeState(f.db, sessionId)).toBe("pending");
		expect(getPiChannel1Baseline(sessionId)).toBe(measured);
		expect(measured).toMatchObject({
			evaluable: false,
			generationInvalidated: true,
		});
		expect(f.messagesLogged().filter((line) => skipLog.test(line))).toEqual([
			"channelNudgeAccounting skipped: work budget exhausted elapsed=22000ms",
		]);
	} finally {
		f.clean();
	}
});

test("accounting entered at 20s stops inside a large walk at the work cutoff and still publishes", async () => {
	const sessionId = "pi-accounting-walk-cutoff";
	const f = fixture(sessionId);
	const input = prose(701);
	try {
		const fast = await f.serve(input);
		const measured = getPiChannel1Baseline(sessionId);
		markChannel1PostReduceGracePending(f.db, sessionId);
		let visits = 0;
		f.refresh.mockImplementationOnce((args) =>
			f.originalRefresh({
				...args,
				stableId: (message, index) => {
					if (++visits === 17) f.advance(21_000);
					return args.stableId?.(message, index);
				},
			}),
		);
		const beforeCapture = captureSequence(sessionId);
		expect(await f.serve(input, "walking")).toBe(fast);
		expect(captureSequence(sessionId)).toBeGreaterThan(beforeCapture);
		expect(
			f
				.messagesLogged()
				.some((line) => line.includes("stage=channelNudgeAccounting")),
		).toBe(false);
		expect(visits).toBeGreaterThanOrEqual(17);
		expect(visits).toBeLessThan(input.length);
		expect(f.metrics).toHaveBeenCalledTimes(1);
		expect(getChannel1NudgeState(f.db, sessionId).postReduceGracePending).toBe(
			true,
		);
		expect(getPiChannel1Baseline(sessionId)).toBe(measured);
		expect(measured).toMatchObject({
			evaluable: false,
			generationInvalidated: true,
		});
		expect(f.messagesLogged().filter((line) => skipLog.test(line))).toEqual([
			"channelNudgeAccounting abandoned: work budget exhausted elapsed=21000ms",
		]);
	} finally {
		f.clean();
	}
});

test("expiry just after the walk leaves grace and Channel 2 untouched", async () => {
	const sessionId = "pi-accounting-post-walk-cutoff";
	const f = fixture(sessionId);
	try {
		const input = prose(3);
		const fast = await f.serve(input);
		const previous = getPiChannel1Baseline(sessionId);
		markChannel1PostReduceGracePending(f.db, sessionId);
		setChannel2NudgeState(f.db, sessionId, "pending");
		f.refresh.mockImplementationOnce((args) => {
			const result = f.originalRefresh(args);
			f.advance(21_000);
			return result;
		});
		expect(await f.serve(input, "walking")).toBe(fast);
		expect(getChannel1NudgeState(f.db, sessionId).postReduceGracePending).toBe(
			true,
		);
		expect(getChannel2NudgeState(f.db, sessionId)).toBe("pending");
		expect(getPiChannel1Baseline(sessionId)).toBe(previous);
		expect(previous).toMatchObject({
			evaluable: false,
			generationInvalidated: true,
		});
	} finally {
		f.clean();
	}
});

test("metrics do not start at 21s even when accounting already completed", async () => {
	const sessionId = "pi-accounting-metrics-cutoff";
	const f = fixture(sessionId);
	try {
		const input = prose(3);
		await f.serve(input);
		const fast = await f.serve(input);
		setSessionWorkMetrics(
			f.db,
			sessionId,
			metricsSentinel.newWorkTokens,
			metricsSentinel.totalInputTokens,
		);
		expect(await f.serve(input, "after-accounting")).toBe(fast);
		expect(f.refresh).toHaveBeenCalledTimes(3);
		expect(f.metrics).toHaveBeenCalledTimes(2);
		expect(getSessionWorkMetrics(f.db, sessionId)).toEqual(metricsSentinel);
		expect(getPiChannel1Baseline(sessionId)).toMatchObject({
			evaluable: true,
			generationInvalidated: false,
		});
	} finally {
		f.clean();
	}
});

test("pending reminder waits through skipped accounting and delivers after the next measured defer", async () => {
	const sessionId = "pi-accounting-next-pass";
	const f = fixture(sessionId);
	const input = reclaimableToolHistory();
	const sendMessage = mock(() => undefined);
	const deliver = () =>
		maybeDeliverChannel2Pi({ sendMessage }, f.db, sessionId);
	try {
		const fast = await f.serve(input);
		const generation = getPiChannel1Baseline(sessionId)?.baselineGeneration;
		if (generation === undefined)
			throw new Error("missing measured generation");
		expect(getChannel2NudgeState(f.db, sessionId)).toBe("pending");
		expect(await f.serve(input, "entry")).toBe(fast);
		expect(deliver()).toBe(false);
		expect(getChannel2NudgeState(f.db, sessionId)).toBe("pending");
		expect(sendMessage).not.toHaveBeenCalled();
		expect(await f.serve(input)).toBe(fast);
		expect(f.refresh.mock.calls.at(-1)?.[0].cacheBusting).toBe(false);
		expect(getPiChannel1Baseline(sessionId)).toMatchObject({
			baselineGeneration: generation + 1,
			evaluable: true,
			generationInvalidated: false,
		});
		expect(deliver()).toBe(true);
		expect(sendMessage).toHaveBeenCalledTimes(1);
		expect(getChannel2NudgeState(f.db, sessionId)).toBe("delivered");
	} finally {
		f.clean();
	}
});

test("after a skip the first measured defer re-arms Channel 2 without comparing stale counts", async () => {
	const sessionId = "pi-accounting-rearm-after-skip";
	const f = fixture(sessionId);
	const rearm = spyOn(channel2Cycle, "rearmChannel2AfterMeasuredCollapse");
	const input = reclaimableToolHistory();
	try {
		const fast = await f.serve(input);
		const previous = getPiChannel1Baseline(sessionId);
		if (!previous) throw new Error("missing prior measurement");
		expect(hygiene.effectivePiTailHygiene(previous).u).toBeGreaterThan(
			CHANNEL1_FLOOR_TOKENS,
		);
		setChannel2NudgeState(f.db, sessionId, "delivered");
		const oldOutput = getTagsBySession(f.db, sessionId).find(
			(row) => row.type === "tool" && row.messageId === "call-0",
		);
		if (!oldOutput) throw new Error("missing reclaimable tool output");
		queuePendingOp(f.db, sessionId, oldOutput.tagNumber, "drop");
		expect(await f.serve(input, "entry")).toBe(fast);
		expect(getChannel2NudgeState(f.db, sessionId)).toBe("delivered");
		rearm.mockClear();

		expect(await f.serve(input)).toBe(fast);
		expect(f.refresh.mock.calls.at(-1)?.[0].cacheBusting).toBe(false);
		const measured = getPiChannel1Baseline(sessionId);
		if (!measured) throw new Error("missing fresh measurement");
		expect(hygiene.effectivePiTailHygiene(measured).u).toBeLessThan(
			CHANNEL1_FLOOR_TOKENS,
		);
		expect(getChannel2NudgeState(f.db, sessionId)).toBe("");
		expect(rearm).toHaveBeenCalledTimes(1);
		// The helper currently ignores previous counts while rebuilding. Verify the
		// caller still withholds them; they did not measure the skipped request.
		expect(rearm.mock.calls[0]?.[0].previous).toBeUndefined();
	} finally {
		rearm.mockRestore();
		f.clean();
	}
});

function persistCalibration(
	db: ReturnType<typeof createTestDb>,
	sessionId: string,
	toolsRatio: number,
	proseRatio: number,
) {
	db.prepare(
		`UPDATE session_meta SET deferred_execute_state = json_set(COALESCE(deferred_execute_state, '{}'), '$.magicContextTokenizerCalibration.active', json(?)) WHERE session_id = ?`,
	).run(
		JSON.stringify({
			revision: `fixture-${toolsRatio}`,
			providerId: "fixture",
			modelId: "fixture",
			systemRatio: 1,
			toolsRatio,
			proseRatio,
			source: "seed",
		}),
		sessionId,
	);
}

test("a defer after skipped accounting re-freezes with the previous ratios when the units match", async () => {
	const sessionId = "pi-accounting-frozen-ratios";
	const f = fixture(sessionId);
	const input = prose(41);
	try {
		await f.serve(input, "fast", () =>
			persistCalibration(f.db, sessionId, 2, 3),
		);
		const bytes = await f.serve(input);
		const previous = getPiChannel1Baseline(sessionId);
		if (!previous) throw new Error("missing prior measurement");
		expect(previous).toMatchObject({
			hygieneUnitsVersion: 2,
			toolsRatio: 2,
			proseRatio: 3,
		});
		persistCalibration(f.db, sessionId, 4, 5);
		expect(await f.serve(input, "entry")).toBe(bytes);
		expect(getPiChannel1Baseline(sessionId)?.evaluable).toBe(false);
		expect(await f.serve(input)).toBe(bytes);
		expect(sessionHygieneUnitsVersion(f.db, sessionId)).toBe(2);
		expect(sessionDecisionCalibration(f.db, sessionId)).toMatchObject({
			toolsRatio: 4,
			proseRatio: 5,
		});
		expect(f.refresh.mock.calls.at(-1)?.[0].cacheBusting).toBe(false);
		const measured = getPiChannel1Baseline(sessionId);
		expect(measured?.baselineGeneration).toBe(previous.baselineGeneration + 1);
		expect(measured?.toolsRatio).toBe(2);
		expect(measured?.proseRatio).toBe(3);
		expect(measured?.baselineT).toBe(previous.baselineT);
	} finally {
		f.clean();
	}
});

test("a cache bust after skipped accounting adopts the current ratios even when the units match", async () => {
	const sessionId = "pi-accounting-bust-after-skip";
	const f = fixture(sessionId);
	const input = reclaimableToolHistory();
	try {
		const bytes = await f.serve(input, "fast", () =>
			persistCalibration(f.db, sessionId, 2, 3),
		);
		const previous = getPiChannel1Baseline(sessionId);
		if (!previous) throw new Error("missing prior measurement");
		expect(previous).toMatchObject({
			hygieneUnitsVersion: 2,
			toolsRatio: 2,
			proseRatio: 3,
		});
		expect(await f.serve(input, "entry")).toBe(bytes);
		expect(previous.evaluable).toBe(false);

		const oldOutput = getTagsBySession(f.db, sessionId).find(
			(row) => row.type === "tool" && row.messageId === "call-0",
		);
		if (!oldOutput) throw new Error("missing reclaimable tool output");
		queuePendingOp(f.db, sessionId, oldOutput.tagNumber, "drop");
		signalPiPendingMaterialization(sessionId);
		const rebuilt = await f.serve(input, "fast", () => {
			// Supply the calibration chosen by the new cache cycle before accounting.
			persistCalibration(f.db, sessionId, 4, 5);
		});
		expect(rebuilt).not.toBe(bytes);
		const refresh = f.refresh.mock.calls.at(-1)?.[0];
		expect(refresh?.cacheBusting).toBe(true);
		expect(refresh?.rebuildBaseline).toBe(true);
		expect(refresh?.hygieneUnitsVersion).toBe(2);
		const measured = getPiChannel1Baseline(sessionId);
		expect(measured?.baselineGeneration).toBe(previous.baselineGeneration + 1);
		expect(measured?.hygieneUnitsVersion).toBe(2);
		expect(measured?.toolsRatio).toBe(4);
		expect(measured?.proseRatio).toBe(5);
	} finally {
		f.clean();
	}
});

for (const failure of ["walk error", "work cutoff"] as const) {
	test(`a ${failure} after units conversion forces a new baseline on a matching defer`, async () => {
		const sessionId = `pi-accounting-unit-transition-${failure.replace(" ", "-")}`;
		const f = fixture(sessionId);
		const input = prose(701);
		try {
			let oldT: number | undefined;
			let oldTail: number | undefined;
			f.refresh.mockImplementationOnce((args) => {
				expect(args.cacheBusting).toBe(true);
				expect(args.hygieneUnitsVersion).toBe(2);
				// Reconstruct the pre-conversion measurement of that exact prefix.
				const old = f.originalRefresh({
					...args,
					calibration: undefined,
					hygieneUnitsVersion: 1,
				});
				oldT = old.baselineT;
				oldTail = old.turnDeltaT;
				setPiChannel1Baseline(sessionId, {
					...old,
					usableWindow: 400_000,
					reducedSinceRefresh: false,
				});
				if (failure === "walk error")
					throw new Error("fixture interrupted the walk");
				let visits = 0;
				return f.originalRefresh({
					...args,
					stableId: (message, index) => {
						if (++visits === 17) f.advance(21_000);
						return args.stableId?.(message, index);
					},
				});
			});
			const before = await f.serve(
				input,
				failure === "work cutoff" ? "walking" : "fast",
				() => {
					expect(sessionHygieneUnitsVersion(f.db, sessionId)).toBe(1);
					setLastNudgeUndropped(f.db, sessionId, 400);
					f.db
						.prepare(
							`UPDATE session_meta SET deferred_execute_state = json_set(COALESCE(deferred_execute_state, '{}'), '$.magicContextTokenizerCalibration.active', json(?)) WHERE session_id = ?`,
						)
						.run(
							JSON.stringify({
								revision: "fixture",
								providerId: "fixture",
								modelId: "fixture",
								systemRatio: 1,
								toolsRatio: 2,
								proseRatio: 2,
								source: "seed",
							}),
							sessionId,
						);
				},
			);
			expect(oldT).toBeGreaterThan(0);
			expect(sessionHygieneUnitsVersion(f.db, sessionId)).toBe(2);
			expect(getLastNudgeUndropped(f.db, sessionId)).toBe(800);
			const abandoned = getPiChannel1Baseline(sessionId);
			expect(abandoned?.evaluable).toBe(false);
			expect(abandoned?.hygieneUnitsVersion).toBe(1);
			setChannel2NudgeState(f.db, sessionId, "pending");
			const sendMessage = mock(() => undefined);
			expect(maybeDeliverChannel2Pi({ sendMessage }, f.db, sessionId)).toBe(
				false,
			);
			expect(getChannel2NudgeState(f.db, sessionId)).toBe("pending");

			expect(await f.serve(input)).toBe(before);
			expect(f.refresh.mock.calls.at(-1)?.[0].cacheBusting).toBe(false);
			const measured = getPiChannel1Baseline(sessionId);
			expect(measured?.hygieneUnitsVersion).toBe(2);
			expect(measured?.baselineGeneration).toBe(2);
			expect(measured?.evaluable).toBe(true);
			expect(measured?.toolsRatio).toBe(2);
			expect(measured?.proseRatio).toBe(2);
			expect(measured?.baselineT).toBe((oldT ?? 0) * 2);
			expect(measured?.turnDeltaT).toBe((oldTail ?? 0) * 2);
			expect(measured?.lastPrefixMismatch).toBeUndefined();
			expect(getChannel2NudgeState(f.db, sessionId)).toBe("");
			expect(sendMessage).not.toHaveBeenCalled();
		} finally {
			f.clean();
		}
	});
}
