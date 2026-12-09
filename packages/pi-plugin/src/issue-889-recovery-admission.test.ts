/**
 * Issue 889 on Pi. A pass in provider-overflow recovery that cannot reclaim
 * enough must not send a request over its limit: the 95% line of the model's
 * usable window while a historian run is still summarizing older history, and
 * the whole usable window once none is. Pi otherwise refuses only a request
 * whose byte count proves it is over the whole context window; dense text
 * (many tokens per byte) passes that check while its token count is far over
 * the window. Pi never arms recovery by itself when the person switches to a
 * smaller model (OpenCode does), so a provider overflow is the recovery tested
 * here.
 */

import { afterEach, beforeEach, expect, it, spyOn } from "bun:test";
import {
	getTagsBySession,
	queuePendingOp,
	updateSessionMeta,
} from "@magic-context/core/features/magic-context/storage";
import {
	addProcessedImageStrippedIds,
	getOverflowState,
	recordOverflowDetected,
	resetEmergencyRecoveryRegistryForTest,
} from "@magic-context/core/features/magic-context/storage-meta-persisted";
import * as operations from "@magic-context/core/hooks/magic-context/apply-operations";
import * as emergencyDrop from "@magic-context/core/hooks/magic-context/emergency-drop";
import { EmergencyFailClosedError } from "@magic-context/core/hooks/magic-context/emergency-fail-closed";
import * as formatting from "@magic-context/core/hooks/magic-context/read-session-formatting";
import { UNKNOWN_FIT_RATIO } from "@magic-context/core/hooks/magic-context/tokenizer-calibration";
import {
	_resetHarnessForTesting,
	setHarness,
} from "@magic-context/core/shared/harness";
import * as logger from "@magic-context/core/shared/logger";
import type { TranscriptPart } from "@magic-context/core/shared/transcript";
import {
	__test,
	clearContextHandlerSession,
	recordPiLiveModel,
	registerPiContextHandler,
	signalPiPendingMaterialization,
} from "./context-handler";
import * as cleanup from "./heuristic-cleanup-pi";
import { resolvePiWindowGeometry } from "./pi-context-limit";
import * as recovery from "./pi-overflow-recovery";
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
import { tokenizePiMessages } from "./tokenize-pi-messages";

beforeEach(() => {
	_resetHarnessForTesting();
	setHarness("pi");
});
afterEach(_resetHarnessForTesting);

const sessionId = "issue-889-pi-recovery";
const modelKey = "mock/mock";
const model = {
	provider: "mock",
	id: "mock",
	contextWindow: 100_000,
	input: ["text", "image"],
};

const STILL_SUMMARIZING =
	"Magic Context is still summarizing older history so this conversation fits the model's context window. Send your message again to continue.";
const NOTHING_LEFT =
	"This conversation no longer fits the model's context window, and Magic Context has no more older history it can summarize. Switch to a model with a larger context window to continue.";

/** Deterministic random words: several tokens per word, under four bytes per token. */
function denseText(seed: number, words: number): string {
	let state = seed;
	const out: string[] = [];
	for (let i = 0; i < words; i++) {
		state = (state * 1103515245 + 12345) % 2147483648;
		out.push(state.toString(36));
	}
	return out.join(" ");
}

/** A request for the records, `turns` long dense records, and a short prompt. */
function records(turns: number) {
	const messages = [userMessage("Review the records", 1)];
	for (let i = 0; i < turns; i++)
		messages.push(
			assistantMessage(`Record ${i}: ${denseText(i + 1, 2_500)}`, i + 2),
		);
	messages.push(userMessage("Continue", turns + 2));
	return messages;
}

/** One dense prompt of `words` words. */
function prompt(words: number) {
	return [userMessage(`Please review: ${denseText(7, words)}`, 1)];
}

function fixture(
	messages: ReturnType<typeof records>,
	options: { untrustedEnvelope?: boolean; protectedTokens?: number } = {},
) {
	const db = createTestDb();
	updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });
	const fake = createFakePi();
	// Without the host's tool registry the fit envelope cannot be measured,
	// so it is untrusted.
	const pi = options.untrustedEnvelope
		? fake.pi
		: {
				...fake.pi,
				getAllTools: () => [
					{
						name: "read",
						description: "Read a file",
						parameters: { type: "object" },
					},
				],
			};
	registerPiContextHandler(pi as never, {
		db,
		protectedTags: 0,
		protectedTokens: options.protectedTokens,
		heuristics: {},
		scheduler: { executeThresholdPercentage: 65 },
	});
	const handler = fake.handlers.get("context");
	if (!handler) throw new Error("missing context handler");
	return {
		db,
		async run(tokens: number, input = messages) {
			const messages = structuredClone(input);
			const ids = messages.map((message) => `entry-${message.timestamp}`);
			const base = fakeContext(sessionId, process.cwd(), ids, messages);
			const branch = base.sessionManager.getBranch().map((entry, i) => ({
				...entry,
				parentId: i ? ids[i - 1] : null,
			}));
			const ctx = {
				...base,
				sessionManager: {
					...base.sessionManager,
					getBranch: () => branch,
					getEntry: (id: string) => branch.find((entry) => entry.id === id),
					getLeafId: () => branch.at(-1)?.id,
				},
				model,
				getSystemPrompt: () => "You are a helpful assistant.",
				getContextUsage: () => ({
					tokens,
					percent: (tokens / model.contextWindow) * 100,
					contextWindow: model.contextWindow,
				}),
			};
			recordPiLiveModel(sessionId, modelKey);
			return (await handler(
				{ messages: [...messages] } as never,
				ctx as never,
			)) as {
				messages: unknown[];
			};
		},
		close() {
			clearContextHandlerSession(sessionId);
			resetEmergencyRecoveryRegistryForTest();
			db.close();
		},
	};
}

const geometry = () => {
	const usableHard =
		resolvePiWindowGeometry({ rawContextWindow: model.contextWindow, model })
			?.usableHard ?? 0;
	return { usableHard, line: Math.floor((usableHard * 95) / 100) };
};

/** Words for a dense prompt whose own count is about `target` tokens. */
function wordsForTokens(target: number): number {
	const count = (words: number) => {
		const counts = tokenizePiMessages(prompt(words) as never);
		return counts.conversation + counts.toolCall;
	};
	const low = count(4_000);
	const high = count(8_000);
	return Math.round(4_000 + ((target - low) * 4_000) / (high - low));
}

/** Serve one pass; returns its message tokens or the refusal. */
async function serve(f: ReturnType<typeof fixture>) {
	try {
		const result = await f.run(40_000);
		const counts = tokenizePiMessages(result.messages as never);
		return {
			served: counts.conversation + counts.toolCall,
			refusal: undefined,
		};
	} catch (error) {
		return { served: undefined, refusal: error };
	}
}

/** A first pass, then the provider rejects the next request as too long. */
async function armProviderOverflow(f: ReturnType<typeof fixture>) {
	await f.run(40_000);
	recordOverflowDetected(
		f.db,
		sessionId,
		undefined,
		modelKey,
		"provider_overflow",
	);
}

function logged(log: ReturnType<typeof spyOn>, text: string): string[] {
	return log.mock.calls
		.map(([, line]) => String(line))
		.filter((line) => line.includes(text));
}

const recoveryImagePrefix = "iVBORw0KGgoAAAA";
const recoveryImageLengths = [300_000, 360_000, 420_000];

function imageToolPair(callId: string, lengths: number[], timestamp: number) {
	const toolName = "generate_image";
	return [
		assistantToolCall(callId, toolName, { subject: callId }, timestamp),
		{
			role: "toolResult" as const,
			toolCallId: callId,
			toolName,
			content: [
				{ type: "text" as const, text: `Generated ${callId}` },
				...lengths.map((length) => ({
					type: "image" as const,
					mimeType: "image/png",
					data: recoveryImagePrefix.repeat(length / recoveryImagePrefix.length),
				})),
			],
			isError: false,
			timestamp: timestamp + 1,
		},
	];
}

function imageToolTag(db: ReturnType<typeof createTestDb>, callId: string) {
	const tag = getTagsBySession(db, sessionId).find(
		(tag) => tag.type === "tool" && tag.messageId === callId,
	);
	if (!tag) throw new Error(`missing tool tag for ${callId}`);
	return tag;
}

async function observeRecoveryImageAccounting() {
	const messages = [userMessage("Compare the images", 1)];
	for (const [i, length] of recoveryImageLengths.entries()) {
		messages.push(...imageToolPair(`image-${i}`, [length], i * 2 + 2));
	}
	messages.push(userMessage("Which one is clearer?", 8));
	const f = fixture(messages);
	try {
		await armProviderOverflow(f);
		queuePendingOp(
			f.db,
			sessionId,
			imageToolTag(f.db, "image-0").tagNumber,
			"drop",
		);

		let writeDepth = 0;
		let begins = 0;
		let ends = 0;
		const exec = f.db.exec.bind(f.db);
		const tx = spyOn(f.db, "exec").mockImplementation((sql) => {
			const result = exec(sql);
			if (sql === "BEGIN IMMEDIATE") {
				begins++;
				writeDepth++;
			} else if (writeDepth > 0 && (sql === "COMMIT" || sql === "ROLLBACK")) {
				ends++;
				writeDepth--;
			}
			return result;
		});
		const depths: number[] = [];
		let pricing = false;
		let serializedImageParts = 0;
		let tokenizedImageParts = 0;
		const stringify = JSON.stringify;
		const json = spyOn(JSON, "stringify").mockImplementation((...args) => {
			const value = args[0] as { type?: string } | null;
			if (pricing && value?.type === "image") serializedImageParts++;
			return Reflect.apply(stringify, JSON, args);
		});
		const estimate = formatting.estimateTokens;
		const tokenizer = spyOn(formatting, "estimateTokens").mockImplementation(
			(text) => {
				if (text.includes(recoveryImagePrefix)) tokenizedImageParts++;
				return estimate(text);
			},
		);
		const price = recovery.piRecoveryToolImageTokens;
		const accounting = spyOn(
			recovery,
			"piRecoveryToolImageTokens",
		).mockImplementation((...args) => {
			depths.push(writeDepth);
			pricing = true;
			try {
				return price(...args);
			} finally {
				pricing = false;
			}
		});
		const log = spyOn(logger, "sessionLog");
		try {
			await f.run(40_000);
			return {
				begins,
				ends,
				depths,
				serializedImageParts,
				tokenizedImageParts,
				stages: logged(log, "heuristic cleanup stage: stage=imageAccounting "),
			};
		} finally {
			log.mockRestore();
			accounting.mockRestore();
			tokenizer.mockRestore();
			json.mockRestore();
			tx.mockRestore();
		}
	} finally {
		f.close();
	}
}

it("does not serialize or tokenize tool-result images to price recovery credit", async () => {
	const { serializedImageParts, tokenizedImageParts } =
		await observeRecoveryImageAccounting();
	expect({ serializedImageParts, tokenizedImageParts }).toEqual({
		serializedImageParts: 0,
		tokenizedImageParts: 0,
	});
});

it("prices recovery tool-result images outside the store write transaction", async () => {
	const { begins, ends, depths } = await observeRecoveryImageAccounting();
	expect(begins).toBeGreaterThan(0);
	expect(ends).toBe(begins);
	expect(depths).not.toBeEmpty();
	expect(depths.filter((depth) => depth !== 0)).toEqual([]);
});

it("prices recovery tool-result images once even with a queued drop", async () => {
	const { depths } = await observeRecoveryImageAccounting();
	expect(depths).toHaveLength(1);
});

it("logs the recovery image-accounting stage with image and byte counts", async () => {
	const { stages } = await observeRecoveryImageAccounting();
	expect(stages).toHaveLength(1);
	expect(stages[0]).toMatch(/elapsed=\d+\.\dms images=3 bytes=1080000$/);
});

function imageCreditFixture(lengths = recoveryImageLengths) {
	return fixture([
		userMessage("Compare the images", 1),
		...imageToolPair("album", lengths, 2),
		...imageToolPair("cover", [240_000], 4),
		assistantToolCall("notes", "read", { path: "notes.txt" }, 6),
		toolResultMessage("notes", "The largest image has the best detail", 7),
		userMessage("Which one is clearer?", 8),
	]);
}

function observePlannerImageCredit() {
	const spy = spyOn(cleanup, "applyPiHeuristicCleanup");
	return {
		read: () =>
			spy.mock.calls.map(([, , , , options]) => {
				const tokens = options.emergency?.toolImageTokens;
				return tokens && Object.fromEntries(tokens);
			}),
		clear: () => spy.mockClear(),
		restore: () => spy.mockRestore(),
	};
}

it("keeps none of a queued three-image result's credit in the emergency planner map", async () => {
	const f = imageCreditFixture();
	const maps = observePlannerImageCredit();
	try {
		await armProviderOverflow(f);
		maps.clear();
		queuePendingOp(
			f.db,
			sessionId,
			imageToolTag(f.db, "album").tagNumber,
			"drop",
		);
		await f.run(40_000);
		expect(maps.read()).toEqual([{ cover: 168_035 }]);
	} finally {
		maps.restore();
		f.close();
	}
});

it("subtracts only the middle image's credit when it is replaced during the drain", async () => {
	const f = imageCreditFixture();
	const maps = observePlannerImageCredit();
	const apply = operations.applyPendingOperations;
	const drain = spyOn(operations, "applyPendingOperations");
	try {
		await armProviderOverflow(f);
		maps.clear();
		const album = imageToolTag(f.db, "album").tagNumber;
		queuePendingOp(
			f.db,
			sessionId,
			imageToolTag(f.db, "notes").tagNumber,
			"drop",
		);
		let replaced = false;
		// Queued drops replace whole results. To have the planner run with one
		// image of a result gone and its other images still present, replace
		// one image of a real result right after the queued drops are applied.
		drain.mockImplementation((...args) => {
			const applied = apply(...args);
			const images = args[2]
				.get(album)
				?.mutationParts?.map(({ part }) => part as TranscriptPart)
				.filter((part) => (part.imageTokens?.() ?? 0) > 0);
			replaced = images?.[1]?.replaceWithSentinel("[image replaced]") ?? false;
			return applied;
		});
		await f.run(40_000);
		expect(replaced).toBe(true);
		expect(maps.read()).toEqual([{ album: 210_035 + 294_035, cover: 168_035 }]);
	} finally {
		drain.mockRestore();
		maps.restore();
		f.close();
	}
});

it("excludes already stripped processed images from the emergency planner map", async () => {
	const f = imageCreditFixture();
	const maps = observePlannerImageCredit();
	try {
		await armProviderOverflow(f);
		maps.clear();
		expect(addProcessedImageStrippedIds(f.db, sessionId, ["entry-3"])).toBe(
			true,
		);
		await f.run(40_000);
		expect(maps.read()).toEqual([{ cover: 168_035 }]);
	} finally {
		maps.restore();
		f.close();
	}
});

it("credits a queued result's images to the planner as mass already removed", async () => {
	const plan = spyOn(emergencyDrop, "planEmergencyDrop");
	async function removedMass(lengths: number[]) {
		const f = imageCreditFixture(lengths);
		try {
			await armProviderOverflow(f);
			queuePendingOp(
				f.db,
				sessionId,
				imageToolTag(f.db, "album").tagNumber,
				"drop",
			);
			plan.mockClear();
			await f.run(40_000);
			expect(plan).toHaveBeenCalledTimes(1);
			return plan.mock.calls[0]?.[0].removedThisPassTokens ?? 0;
		} finally {
			f.close();
		}
	}
	try {
		// Keep the same result slots and replacement text, varying only the
		// image lengths that the pre-drain snapshot sees.
		const smallImages = await removedMass([300, 600, 900]);
		const withImages = await removedMass(recoveryImageLengths);
		expect(withImages - smallImages).toBeCloseTo(
			(210_035 + 252_035 + 294_035 - (245 + 455 + 665)) * UNKNOWN_FIT_RATIO,
		);
	} finally {
		plan.mockRestore();
	}
});

it("does not snapshot the pre-drain mass when no drop is queued", async () => {
	const f = imageCreditFixture();
	const snapshot = spyOn(cleanup, "snapshotPiEmergencyServedMass");
	const plan = spyOn(emergencyDrop, "planEmergencyDrop");
	try {
		await armProviderOverflow(f);
		await f.run(40_000);
		expect(plan).toHaveBeenCalledTimes(1);
		expect(snapshot).not.toHaveBeenCalled();
	} finally {
		plan.mockRestore();
		snapshot.mockRestore();
		f.close();
	}
});

it("logs image bytes at fixed visual cost on an ordinary force-band pass", async () => {
	const f = imageCreditFixture();
	const maps = observePlannerImageCredit();
	const log = spyOn(logger, "sessionLog");
	try {
		await f.run(40_000);
		maps.clear();
		log.mockClear();
		await f.run(97_000);
		expect(maps.read()).toEqual([{ album: 3_600, cover: 1_200 }]);
		const stages = logged(
			log,
			"heuristic cleanup stage: stage=imageAccounting ",
		);
		expect(stages).toHaveLength(1);
		expect(stages[0]).toMatch(/images=4 bytes=1320000$/);
	} finally {
		log.mockRestore();
		maps.restore();
		f.close();
	}
});

it("does not account for images when only routine heuristics run", async () => {
	const f = imageCreditFixture();
	const heuristics = spyOn(cleanup, "applyPiHeuristicCleanup");
	const log = spyOn(logger, "sessionLog");
	try {
		await f.run(40_000);
		heuristics.mockClear();
		log.mockClear();
		signalPiPendingMaterialization(sessionId, "user_flush");
		await f.run(40_000);
		expect(
			heuristics.mock.calls.map(([, , , , options]) => options.routine),
		).toEqual([true]);
		expect(
			logged(log, "heuristic cleanup stage: stage=imageAccounting "),
		).toEqual([]);
	} finally {
		log.mockRestore();
		heuristics.mockRestore();
		f.close();
	}
});

it("refuses a recovery request over the whole window when no historian run can summarize more (issue 889)", async () => {
	const f = fixture(records(16));
	const log = spyOn(logger, "sessionLog");
	try {
		await armProviderOverflow(f);
		const { served, refusal } = await serve(f);
		if (served !== undefined)
			console.log(
				`ISSUE889_PI sent a recovery request of about ${served} message tokens; window ${geometry().usableHard}`,
			);
		expect(served).toBeUndefined();
		expect(refusal).toBeInstanceOf(EmergencyFailClosedError);
		// Nothing is left to summarize, so the notice does not ask to send again.
		expect((refusal as Error).message).toBe(NOTHING_LEFT);
		expect(logged(log, "recovery request still over the window")[0]).toContain(
			"against the whole window",
		);
		const overflow = getOverflowState(f.db, sessionId);
		expect(overflow.needsEmergencyRecovery).toBe(true);
		expect(overflow.emergencyRecoveryOrigin).toBe("provider_overflow");
	} finally {
		log.mockRestore();
		f.close();
	}
});

it("holds a recovery request to the 95% line while a historian run is in flight, and continues recovery on the next turn", async () => {
	const { usableHard, line } = geometry();
	// Between the 95% line and the window: it fits, but a run in flight can
	// still bring it under the line.
	const f = fixture(
		prompt(wordsForTokens(line + Math.floor((usableHard - line) / 3))),
	);
	const log = spyOn(logger, "sessionLog");
	let restoreHistorian: (() => void) | undefined;
	try {
		await armProviderOverflow(f);
		restoreHistorian = __test.setInFlightHistorianForTests(
			sessionId,
			Promise.resolve(),
		);
		const first = await serve(f);
		expect(first.served).toBeUndefined();
		expect(first.refusal).toBeInstanceOf(EmergencyFailClosedError);
		expect((first.refusal as Error).message).toBe(STILL_SUMMARIZING);
		const refusedAt = Number(
			logged(log, "recovery request still over the window")[0]?.match(
				/about (\d+) tokens against the 95% line/,
			)?.[1],
		);
		expect(refusedAt).toBeGreaterThan(line);
		expect(refusedAt).toBeLessThanOrEqual(usableHard);
		// The refusal leaves recovery armed, so the next turn is a recovery pass.
		expect(getOverflowState(f.db, sessionId).needsEmergencyRecovery).toBe(true);

		// The run finished without bringing the request under the line, and
		// none is in flight now: the request fits the window, so it is sent and
		// recovery ends.
		restoreHistorian();
		restoreHistorian = undefined;
		log.mockClear();
		const second = await serve(f);
		expect(second.refusal).toBeUndefined();
		expect(second.served ?? 0).toBeGreaterThan(line);
		expect(logged(log, "recovery request admitted")).toHaveLength(1);
		expect(getOverflowState(f.db, sessionId).needsEmergencyRecovery).toBe(
			false,
		);
	} finally {
		restoreHistorian?.();
		log.mockRestore();
		f.close();
	}
});

it("sends a provider-overflow recovery request that fits under the 95% line, and ends recovery", async () => {
	const f = fixture(records(3));
	const log = spyOn(logger, "sessionLog");
	try {
		await armProviderOverflow(f);
		const { served, refusal } = await serve(f);
		expect(refusal).toBeUndefined();
		expect(served ?? 0).toBeGreaterThan(0);
		expect(served ?? Number.POSITIVE_INFINITY).toBeLessThan(
			geometry().usableHard * 0.95,
		);
		expect(logged(log, "recovery request admitted")).toHaveLength(1);
		expect(getOverflowState(f.db, sessionId).needsEmergencyRecovery).toBe(
			false,
		);
	} finally {
		log.mockRestore();
		f.close();
	}
});

it("admits the first armed pass after the historian finishes with a large protected image", async () => {
	const image = {
		type: "image",
		mimeType: "image/png",
		data: "A".repeat(1_200_000),
	} as const;
	const imagePrompt = userMessage(
		[{ type: "text", text: "Continue with this image" }, image],
		2,
	);
	const input = [
		userMessage(
			`Review these older records: ${denseText(7, wordsForTokens(geometry().line + 1_000))}`,
			1,
		),
		imagePrompt,
	];
	const f = fixture(input, { protectedTokens: 5_000 });
	const log = spyOn(logger, "sessionLog");
	let restoreHistorian: (() => void) | undefined;
	try {
		await armProviderOverflow(f);
		restoreHistorian = __test.setInFlightHistorianForTests(
			sessionId,
			Promise.resolve(),
		);
		await expect(f.run(40_000)).rejects.toThrow(STILL_SUMMARIZING);
		expect(logged(log, "recovery request still over the window")[0]).toMatch(
			/about \d+ tokens against the 95% line \d+ of \d+; imageParts=1;/,
		);
		expect(getOverflowState(f.db, sessionId).needsEmergencyRecovery).toBe(true);

		// Model the older records leaving the request once the historian is done.
		// The last user prompt and its image still have to be sent.
		restoreHistorian();
		restoreHistorian = undefined;
		const result = await f.run(40_000, [imagePrompt]);
		expect(result.messages).toContainEqual(
			expect.objectContaining({
				content: expect.arrayContaining([image]),
			}),
		);
		const admitted = logged(log, "recovery request admitted");
		expect(admitted).toHaveLength(1);
		const tokens = Number(admitted[0]?.match(/about (\d+) tokens/)?.[1]);
		expect(tokens).toBeGreaterThanOrEqual(1_200);
		expect(tokens).toBeLessThan(geometry().line);
		expect(getOverflowState(f.db, sessionId).needsEmergencyRecovery).toBe(
			false,
		);
	} finally {
		restoreHistorian?.();
		log.mockRestore();
		f.close();
	}
});

it("admits a protected image on the first retry of a gateway body-size refusal", async () => {
	const image = {
		type: "image",
		mimeType: "image/png",
		data: "A".repeat(1_200_000),
	} as const;
	const f = fixture(
		[
			userMessage(
				[{ type: "text", text: "Continue with this image" }, image],
				1,
			),
		],
		{ protectedTokens: 5_000 },
	);
	const log = spyOn(logger, "sessionLog");
	let restoreHistorian: (() => void) | undefined;
	try {
		await f.run(40_000);
		const failure = handlePiProviderFailure({
			db: f.db,
			sessionId,
			message: {
				role: "assistant",
				provider: model.provider,
				model: model.id,
				errorMessage:
					'413: {"message":"Request bodies must be at most 64 MiB. Please reduce the length of the messages or attachments, or run compaction.","type":"invalid_request_error","code":"context_length_exceeded"}',
			},
		});
		expect(failure).toEqual({
			kind: "overflow",
			source: "magic-context",
			matchedPattern: "reduce the length of the messages",
		});
		expect(getOverflowState(f.db, sessionId).emergencyRecoveryOrigin).toBe(
			"provider_overflow",
		);
		restoreHistorian = __test.setInFlightHistorianForTests(
			sessionId,
			Promise.resolve(),
		);
		const result = await f.run(40_000);
		expect(result.messages).toContainEqual(
			expect.objectContaining({
				content: expect.arrayContaining([image]),
			}),
		);
		expect(logged(log, "recovery request admitted")[0]).toContain(
			`within ${geometry().line} of`,
		);
		expect(getOverflowState(f.db, sessionId).needsEmergencyRecovery).toBe(
			false,
		);
	} finally {
		restoreHistorian?.();
		log.mockRestore();
		f.close();
	}
});

it("says once that it cannot count a recovery request when the fit envelope is untrusted, and keeps recovery armed", async () => {
	const f = fixture(records(3), { untrustedEnvelope: true });
	const log = spyOn(logger, "sessionLog");
	try {
		await armProviderOverflow(f);
		for (let turn = 0; turn < 2; turn++) {
			const { refusal } = await serve(f);
			// Only the byte-count check applies, and this request passes it.
			expect(refusal).toBeUndefined();
			// Nothing proved the request fits, so recovery is not ended; the
			// next turn is a recovery pass again.
			expect(getOverflowState(f.db, sessionId).needsEmergencyRecovery).toBe(
				true,
			);
		}
		expect(logged(log, "recovery request admitted")).toHaveLength(0);
		expect(
			logged(
				log,
				"recovery request not counted: the fit envelope is untrusted",
			),
		).toHaveLength(1);
	} finally {
		log.mockRestore();
		f.close();
	}
});
