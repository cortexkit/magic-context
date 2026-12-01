import { expect, spyOn, test } from "bun:test";
import {
	getOrCreateSessionMeta,
	updateSessionMeta,
} from "@magic-context/core/features/magic-context/storage-meta";
import * as emergency from "@magic-context/core/hooks/magic-context/emergency-drop";
import { estimateTokens } from "@magic-context/core/hooks/magic-context/read-session-formatting";
import {
	_resetHarnessForTesting,
	setHarness,
} from "@magic-context/core/shared/harness";
import { closeQuietly } from "@magic-context/core/shared/sqlite-helpers";
import {
	clearContextHandlerSession,
	registerPiContextHandler,
} from "./context-handler";
import { persistPiPressureFromMessageEnd } from "./index";
import { isPiPersistedProjection } from "./pi-pressure";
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

function fixture(harness: "pi" | "omp", suffix: string, newestTokens: number) {
	const db = createTestDb();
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
	async function pass(tokens = 0, prime = false) {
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
				model,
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
		provider: (tokens: number) =>
			persistPiPressureFromMessageEnd({
				...pressureEvent,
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
			expect(isPiPersistedProjection(f.sessionId, f.read())).toBe(false);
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
		expect(isPiPersistedProjection(f.sessionId, f.read())).toBe(true);
		f.db.exec(`CREATE TRIGGER reject_reading BEFORE UPDATE OF last_input_tokens ON session_meta
			BEGIN SELECT RAISE(FAIL, 'test rejected pressure write'); END`);
		await expect(f.provider(34_702)).rejects.toThrow(
			"test rejected pressure write",
		);
		expect(f.read()).toBe(34_702);
		expect(isPiPersistedProjection(f.sessionId, f.read())).toBe(true);
		f.db.exec("DROP TRIGGER reject_reading");
		await f.provider(34_702);
		expect(f.read()).toBe(34_702);
		expect(isPiPersistedProjection(f.sessionId, f.read())).toBe(false);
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
