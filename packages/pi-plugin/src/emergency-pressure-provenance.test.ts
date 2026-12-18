import { expect, spyOn, test } from "bun:test";
import { join } from "node:path";
import { sessionDecisionCalibration } from "@magic-context/core/features/magic-context/session-decision-calibration";
import {
	getOrCreateSessionMeta,
	updateSessionMeta,
} from "@magic-context/core/features/magic-context/storage-meta";
import { queuePendingOp } from "@magic-context/core/features/magic-context/storage-ops";
import { getTagsBySession } from "@magic-context/core/features/magic-context/storage-tags";
import * as emergency from "@magic-context/core/hooks/magic-context/emergency-drop";
import { estimateTokens } from "@magic-context/core/hooks/magic-context/read-session-formatting";
import {
	_resetHarnessForTesting,
	setHarness,
} from "@magic-context/core/shared/harness";
import {
	createSqliteTurnDatabase,
	type Database,
} from "@magic-context/core/shared/sqlite";
import { closeQuietly } from "@magic-context/core/shared/sqlite-helpers";
import {
	cleanupTestTempDir,
	createTestTempDir,
} from "@magic-context/core/shared/test-temp-dir";
import {
	clearContextHandlerSession,
	registerPiContextHandler,
} from "./context-handler";
import { persistPiPressureFromMessageEnd } from "./index";
import { isPiPersistedProjection } from "./pi-pressure";
import { handlePiProviderFailure } from "./provider-error-recovery-pi";
import {
	assistantToolCall,
	createFakePi,
	createTestDb,
	fakeContext,
	toolResultMessage,
	userMessage,
} from "./test-utils.test";

const windowTokens = 48_000;
const model = {
	provider: "gateway",
	id: "unknown-model",
	contextWindow: windowTokens,
	maxTokens: 8_192,
};

function fixture(
	harness: "pi" | "omp",
	suffix: string,
	newestTokens: number,
	path?: string,
) {
	const db = createTestDb(path);
	_resetHarnessForTesting();
	setHarness(harness);
	const sessionId = `${harness}-emergency-reading-${suffix}`;
	const fake = createFakePi();
	const newest = "word ".repeat(newestTokens - 1);
	const plan = spyOn(emergency, "planEmergencyDrop");
	updateSessionMeta(db, sessionId, {
		piStableIdScheme: 1,
		isSubagent: harness === "omp",
		lastResponseTime: Date.now(),
	});
	const messages = () => [
		userMessage("Inspect the reports", 1),
		assistantToolCall("previous", "read", { path: "previous" }, 2),
		toolResultMessage("previous", "previous ".repeat(7_999), 3),
		assistantToolCall("latest", "read", { path: "latest" }, 4),
		toolResultMessage("latest", newest, 5),
	];
	async function pass(tokens = 0, prime = false, requestModel = model) {
		const raw = messages();
		if (prime) raw.splice(-2);
		const ctx = fakeContext(
			sessionId,
			process.cwd(),
			["u", "a1", "t1", "a2", "t2"].slice(0, raw.length),
			raw,
		);
		const handler = fake.handlers.get("context");
		if (!handler) throw new Error("context handler was not registered");
		await handler(
			{ messages: raw } as never,
			{
				...ctx,
				model: requestModel,
				getContextUsage: () => ({
					tokens,
					percent: (tokens / windowTokens) * 100,
					contextWindow: windowTokens,
				}),
			} as never,
		);
	}
	function register() {
		registerPiContextHandler(fake.pi as never, {
			db,
			heuristics: {},
			protectedTags: 0,
			scheduler: { executeThresholdPercentage: 65 },
		});
	}
	const pressureEvent = {
		db,
		sessionId,
		piContextWindow: windowTokens,
		piModel: model,
	};
	return {
		db,
		sessionId,
		newest,
		plan,
		pass,
		register,
		read: () => getOrCreateSessionMeta(db, sessionId).lastInputTokens,
		isProjection: () =>
			isPiPersistedProjection(
				db,
				sessionId,
				getOrCreateSessionMeta(db, sessionId),
			),
		provider: (tokens: number, writer: Database = db) =>
			persistPiPressureFromMessageEnd({
				...pressureEvent,
				db: writer,
				message: {
					...assistantToolCall("latest", "read", {}, 4),
					provider: model.provider,
					model: model.id,
					usage: { input: tokens, output: 1 },
				},
			}),
		projected: (tokens: number) =>
			persistPiPressureFromMessageEnd({
				...pressureEvent,
				message: messages().at(-1),
				piTokens: tokens,
			}),
		close() {
			plan.mockRestore();
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
			_resetHarnessForTesting();
		},
	};
}

test("Pi main and OMP subagent plan with the switched model and retain its ratio", async () => {
	const gpt = { ...model, id: "gpt-5" };
	const claude = { ...model, id: "claude-opus-5" };
	for (const harness of ["pi", "omp"] as const) {
		const f = fixture(harness, "model-switch", 4_515);
		const measure = spyOn(emergency, "measureEmergencyTag");
		try {
			f.register();
			await f.pass(1_000, true, gpt);
			updateSessionMeta(f.db, f.sessionId, {
				lastObservedModelKey: "gateway/gpt-5",
			});
			sessionDecisionCalibration(f.db, f.sessionId, {
				bustPermitted: true,
				modelKey: "gateway/gpt-5",
			});
			const olderTool = getTagsBySession(f.db, f.sessionId).find(
				(tag) => tag.type === "tool",
			);
			if (!olderTool) throw new Error("fixture must tag the older tool output");
			queuePendingOp(f.db, f.sessionId, olderTool.tagNumber, "drop");
			await f.pass(34_702, false, claude);
			expect(f.plan).toHaveBeenCalled();
			expect([
				...new Set(measure.mock.calls.map((call) => call[2].toolsRatio)),
			]).toEqual([1.551639]);
			await f.pass(1_000, false, claude);
			expect(sessionDecisionCalibration(f.db, f.sessionId)).toMatchObject({
				modelKey: "gateway/claude-opus-5",
				toolsRatio: 1.551639,
			});
			await f.pass(1_000, false, gpt);
			expect(sessionDecisionCalibration(f.db, f.sessionId).toolsRatio).toBe(
				0.84,
			);
		} finally {
			measure.mockRestore();
			f.close();
		}
	}
});

test("OMP first adoption uses the request model without waiting for its reply", async () => {
	const f = fixture("omp", "model-first-adoption", 4_515);
	const claude = { ...model, id: "claude-opus-5" };
	try {
		f.register();
		await f.pass(1_000, true, claude);
		updateSessionMeta(f.db, f.sessionId, {
			lastObservedModelKey: "gateway/gpt-5",
		});
		expect(sessionDecisionCalibration(f.db, f.sessionId).modelKey).toBe(
			"unknown/unknown",
		);
		const olderTool = getTagsBySession(f.db, f.sessionId).find(
			(tag) => tag.type === "tool",
		);
		if (!olderTool) throw new Error("fixture must tag the older tool output");
		queuePendingOp(f.db, f.sessionId, olderTool.tagNumber, "drop");
		await f.pass(34_702, false, claude);
		expect(sessionDecisionCalibration(f.db, f.sessionId).modelKey).toBe(
			"gateway/claude-opus-5",
		);
	} finally {
		f.close();
	}
});

function plannedSize(plan: Parameters<typeof emergency.planEmergencyDrop>[0]) {
	const added = plan.floorTags.reduce(
		(n, tag) => n + (tag.sinceReading ? (tag.servedTokens ?? 0) : 0),
		0,
	);
	return plan.currentTotalInputTokens + added;
}

test("Pi and OMP emergency planning counts the newest output once in both measured projection paths", async () => {
	const counts = [];
	for (const sample of [
		{
			harness: "omp",
			provider: 27_020,
			live: 34_702,
			newest: 7_979,
			wire: 34_990,
		},
		// Pi dropped an older result before sending. Use the last provider count
		// plus the tokenized newest result to model the request before that drop.
		{
			harness: "pi",
			provider: 30_149,
			live: 34_155,
			newest: 4_515,
			wire: 34_664,
		},
	] as const) {
		const f = fixture(sample.harness, "projection", sample.newest);
		try {
			f.register();
			await f.pass(1_000, true);
			await f.provider(sample.provider);
			if (sample.harness === "omp") await f.projected(sample.live);
			expect(f.read()).toBe(
				sample.harness === "omp" ? sample.live : sample.provider,
			);
			await f.pass(sample.live);
			const input = f.plan.mock.calls[0]?.[0];
			if (!input)
				throw new Error(`${sample.harness} did not plan an emergency drop`);
			expect(input.currentTotalInputTokens).toBe(sample.live);
			expect(input.floorTags.filter((tag) => tag.type === "tool")).toHaveLength(
				2,
			);
			const newest = estimateTokens(f.newest);
			expect(newest).toBe(sample.newest);
			// Use the measured fixed mass with an independently tokenized newest output.
			const fixed = sample.wire - sample.newest;
			counts.push({
				harness: sample.harness,
				planned: plannedSize(input),
				wire: fixed + newest,
			});
		} finally {
			f.close();
		}
	}
	expect(counts).toEqual([
		{ harness: "omp", planned: 34_702, wire: 34_990 },
		{ harness: "pi", planned: 34_155, wire: 34_664 },
	]);
});

test("Pi and OMP discard persisted pressure on the first pass after restart", async () => {
	for (const harness of ["pi", "omp"] as const) {
		const f = fixture(harness, "restart", 4_515);
		try {
			f.register();
			await f.pass(1_000, true);
			if (harness === "omp") await f.projected(34_702);
			else await f.provider(34_702);
			expect(f.read()).toBe(34_702);
			clearContextHandlerSession(f.sessionId);
			f.register();
			expect(f.isProjection()).toBe(false);
			await f.pass();
			expect(f.read()).toBe(0);
			expect(f.plan).not.toHaveBeenCalled();
		} finally {
			f.close();
		}
	}
});

test("a failed pressure write cannot relabel a stored projection with the same count", async () => {
	const f = fixture("omp", "failed-write", 7_979);
	try {
		await f.projected(34_702);
		expect(f.read()).toBe(34_702);
		expect(f.isProjection()).toBe(true);
		f.db.exec(`CREATE TRIGGER reject_reading BEFORE UPDATE OF last_input_tokens ON session_meta
			BEGIN SELECT RAISE(FAIL, 'test rejected pressure write'); END`);
		await expect(f.provider(34_702)).rejects.toThrow(
			"test rejected pressure write",
		);
		expect(f.read()).toBe(34_702);
		expect(f.isProjection()).toBe(true);
		f.db.exec("DROP TRIGGER reject_reading");
		await f.provider(34_702);
		expect(f.read()).toBe(34_702);
		expect(f.isProjection()).toBe(false);
	} finally {
		f.close();
	}
});

test("a provider reading still accounts for the tool output that came after it", async () => {
	const f = fixture("pi", "provider", 4_515);
	try {
		f.register();
		await f.pass(1_000, true);
		await f.provider(34_702);
		await f.pass();
		const input = f.plan.mock.calls[0]?.[0];
		expect(input?.currentTotalInputTokens).toBe(34_702);
		expect(
			input?.floorTags.filter((tag) => tag.type === "tool" && tag.sinceReading),
		).toHaveLength(1);
	} finally {
		f.close();
	}
});

test("an equal provider count written by another connection is not a projection", async () => {
	const { dir } = createTestTempDir("pi-projection-writers-");
	const path = join(dir, "context.db");
	const f = fixture("omp", "second-provider-writer", 7_979, path);
	const writer = createSqliteTurnDatabase(path);
	try {
		f.register();
		await f.pass(1_000, true);
		updateSessionMeta(f.db, f.sessionId, {
			lastResponseTime: Date.now() - 1_000,
		});
		await f.projected(34_702);
		const before = getOrCreateSessionMeta(f.db, f.sessionId);
		await f.provider(34_702, writer);
		const after = getOrCreateSessionMeta(f.db, f.sessionId);
		expect(after.lastInputTokens).toBe(before.lastInputTokens);
		expect(after.lastResponseTime).toBeGreaterThan(before.lastResponseTime);
		expect(after.lastContextPercentage).toBe(before.lastContextPercentage);
		expect(after.lastUsageContextLimit).toBe(before.lastUsageContextLimit);
		await f.pass();
		const input = f.plan.mock.calls[0]?.[0];
		expect(input?.currentTotalInputTokens).toBe(34_702);
		expect(
			input?.floorTags.filter((tag) => tag.type === "tool" && tag.sinceReading),
		).toHaveLength(1);
	} finally {
		closeQuietly(writer);
		f.close();
		cleanupTestTempDir(dir);
	}
});

test("a same-process overflow count invalidates the label even if the row still matches", async () => {
	const f = fixture("omp", "equal-overflow-reading", 7_979);
	try {
		await f.projected(40_021);
		const before = getOrCreateSessionMeta(f.db, f.sessionId);
		expect(f.isProjection()).toBe(true);
		expect(
			handlePiProviderFailure({
				db: f.db,
				sessionId: f.sessionId,
				message: {
					role: "assistant",
					provider: model.provider,
					model: model.id,
					errorMessage: "prompt is too long: 40021 tokens > 40000 maximum",
				},
			}).kind,
		).toBe("overflow");
		const after = getOrCreateSessionMeta(f.db, f.sessionId);
		expect(after.lastInputTokens).toBe(before.lastInputTokens);
		expect(after.lastResponseTime).toBe(before.lastResponseTime);
		expect(after.lastContextPercentage).toBe(before.lastContextPercentage);
		expect(after.lastUsageContextLimit).toBe(before.lastUsageContextLimit);
		expect(f.isProjection()).toBe(false);
	} finally {
		f.close();
	}
});

// Known limit, pinned as it behaves today. The projection label lives in the
// process that wrote the projection. When a second connection to the same
// store (another process with the same session open) records a provider
// overflow whose parsed count ties the projection, the stored row offers
// nothing to tell the two writes apart: the overflow sets the recovery flag,
// its origin and the safe-input floor, but each may already hold the value it
// writes (a recovery still armed when the tool result was projected, and an
// overflow message that names no limit). The first connection then takes the
// overflow count for its own projection and counts the newest tool output once
// too few, until the next provider reading clears the label. The fixture runs
// a Pi main session and an Oh My Pi subagent.
test("another connection's overflow count that ties the projection keeps the label", async () => {
	for (const harness of ["pi", "omp"] as const) {
		const { dir } = createTestTempDir("pi-projection-overflow-");
		const path = join(dir, "context.db");
		const f = fixture(harness, "second-overflow-writer", 7_979, path);
		const writer = createSqliteTurnDatabase(path);
		const overflow = (db: Database, errorMessage: string) =>
			handlePiProviderFailure({
				db,
				sessionId: f.sessionId,
				message: {
					role: "assistant",
					provider: model.provider,
					model: model.id,
					errorMessage,
				},
			}).kind;
		const row = () =>
			JSON.stringify(
				f.db
					.prepare("SELECT * FROM session_meta WHERE session_id = ?")
					.get(f.sessionId),
			);
		const newerTools = () =>
			f.plan.mock.calls
				.at(-1)?.[0]
				.floorTags.filter((tag) => tag.type === "tool" && tag.sinceReading)
				.length;
		try {
			f.register();
			await f.pass(1_000, true);
			await f.projected(40_021);
			expect(f.isProjection()).toBe(true);
			const before = getOrCreateSessionMeta(f.db, f.sessionId);
			expect(
				overflow(writer, "prompt is too long: 40021 tokens > 40000 maximum"),
			).toBe("overflow");
			const after = getOrCreateSessionMeta(f.db, f.sessionId);
			expect(after.lastInputTokens).toBe(before.lastInputTokens);
			expect(after.lastResponseTime).toBe(before.lastResponseTime);
			expect(after.lastContextPercentage).toBe(before.lastContextPercentage);
			expect(after.lastUsageContextLimit).toBe(before.lastUsageContextLimit);
			expect(f.isProjection()).toBe(true);
			f.plan.mockClear();
			await f.pass();
			expect(newerTools()).toBe(0);
			// A provider reading clears the label; the newest output counts again.
			await f.provider(40_021);
			f.plan.mockClear();
			await f.pass();
			expect(newerTools()).toBe(1);

			// With a recovery still armed when the tool result is projected, a
			// tying overflow that names no limit changes no column of the session
			// row at all, so no stored field can carry the difference.
			expect(
				overflow(f.db, "prompt is too long: 41000 tokens > 40000 maximum"),
			).toBe("overflow");
			await f.projected(39_000);
			expect(f.isProjection()).toBe(true);
			const armed = row();
			expect(JSON.parse(armed).needs_emergency_recovery).toBe(1);
			expect(overflow(writer, "prompt is too long: 39000 tokens")).toBe(
				"overflow",
			);
			expect(row()).toBe(armed);
			expect(f.isProjection()).toBe(true);
		} finally {
			closeQuietly(writer);
			f.close();
			cleanupTestTempDir(dir);
		}
	}
});

test("the legacy count update cannot inherit a projection when any remembered field differs", async () => {
	const f = fixture("omp", "legacy-count-write", 7_979);
	try {
		const tokens = 34_702;
		await f.projected(tokens);
		const before = getOrCreateSessionMeta(f.db, f.sessionId);
		for (const change of [
			{ lastInputTokens: tokens + 1 },
			{ lastResponseTime: before.lastResponseTime + 1 },
			{ lastContextPercentage: before.lastContextPercentage + 1 },
			{ lastUsageContextLimit: before.lastUsageContextLimit + 1 },
		]) {
			// The previous release writes through this storage helper and doesn't
			// know about the projection label in this process.
			updateSessionMeta(f.db, f.sessionId, {
				lastInputTokens: tokens,
				...change,
			});
			expect(f.isProjection()).toBe(false);
			updateSessionMeta(f.db, f.sessionId, {
				lastResponseTime: before.lastResponseTime,
				lastContextPercentage: before.lastContextPercentage,
				lastUsageContextLimit: before.lastUsageContextLimit,
			});
			await f.projected(tokens);
		}
		updateSessionMeta(f.db, f.sessionId, { lastResponseTime: 0 });
		await f.projected(tokens);
		expect(f.isProjection()).toBe(false);
	} finally {
		f.close();
	}
});
