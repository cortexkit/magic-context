import { afterAll, afterEach, describe, expect, it } from "bun:test";
import { mkdirSync } from "node:fs";
import { join } from "node:path";
import { SessionManager } from "@earendil-works/pi-coding-agent";
import { appendCompartments } from "@magic-context/core/features/magic-context/compartment-storage";
import {
	clearPendingPiCompactionMarkerStateIf,
	getPendingPiCompactionMarkerState,
	setPendingPiCompactionMarkerState,
	updateSessionMeta,
} from "@magic-context/core/features/magic-context/storage";
import {
	_resetHarnessForTesting,
	setHarness,
} from "@magic-context/core/shared/harness";
import { closeQuietly } from "@magic-context/core/shared/sqlite-helpers";
import { useInProcessHostTimeZone } from "../../e2e-tests/src/host-time-zone";
import { createTestTempDir } from "../../plugin/src/shared/test-temp-dir";
import { pinOmpLoggerFiles } from "./__tests__/omp-log-files";
import {
	type ApplyDeferredPiCompactionMarkerDeps,
	applyDeferredPiCompactionMarker,
} from "./compaction-marker-manager-pi";
import {
	clearContextHandlerSession,
	__test as contextHandlerInternals,
	registerPiContextHandler,
	signalPiDeferredHistoryRefresh,
	signalPiDeferredMaterialization,
} from "./context-handler";
import { adaptPiAppendCompaction } from "./pi-append-compaction";
import { __setPiHarnessKindForTesting } from "./pi-harness-kind";
import { stagePiRecompMarker } from "./pi-recomp-marker";
import { createFakePi, createTestDb, userMessage } from "./test-utils.test";

const MARKER_SUMMARY = "MAGIC_CONTEXT_TOKENS_BEFORE_SUMMARY";
const STAGED_CHUNK_TOKENS = 653;

// Oh My Pi reads its config and log directories from the environment at import
// time, so point them at a throwaway root before loading any OMP module.
const { dir: hostRoot, cleanup: cleanupHostRoot } = createTestTempDir(
	"mc-pi-test-xdg-",
	"tokens-before",
);
const hostEnv: Record<string, string> = {
	HOME: join(hostRoot, "home"),
	XDG_DATA_HOME: join(hostRoot, "home", ".local", "share"),
	XDG_CONFIG_HOME: join(hostRoot, "home", ".config"),
	XDG_STATE_HOME: join(hostRoot, "home", ".local", "state"),
	XDG_CACHE_HOME: join(hostRoot, "home", ".cache"),
	PI_CODING_AGENT_DIR: join(hostRoot, "agent"),
	ANTHROPIC_API_KEY: "test-key",
};
const previousHostEnv = Object.fromEntries(
	Object.keys(hostEnv).map((key) => [key, process.env[key]]),
);
for (const [key, value] of Object.entries(hostEnv)) {
	mkdirSync(value, { recursive: true });
	process.env[key] = value;
}

const OMP_18_PACKAGE = "omp-coding-agent-1812";
const OMP_19_PACKAGE = "omp-coding-agent-1988";
await pinOmpLoggerFiles(hostRoot, [OMP_18_PACKAGE, OMP_19_PACKAGE]);
const omp1812 = await import(OMP_18_PACKAGE);
const omp1988 = await import(OMP_19_PACKAGE);

afterAll(() => {
	for (const [key, value] of Object.entries(previousHostEnv)) {
		if (value === undefined) delete process.env[key];
		else process.env[key] = value;
	}
	cleanupHostRoot();
});

afterEach(() => {
	__setPiHarnessKindForTesting(undefined);
	_resetHarnessForTesting();
});

interface SmLike {
	appendMessage(message: never): string;
	getBranch(): unknown[];
	getSessionId(): string;
	getLeafId?(): string | null;
}

function appendUser(sm: SmLike, text: string, ts: number): string {
	return sm.appendMessage({
		role: "user",
		content: text,
		timestamp: ts,
	} as never);
}

function appendAssistant(
	sm: SmLike,
	text: string,
	usage: {
		input: number;
		output: number;
		cacheRead?: number;
		cacheWrite?: number;
		totalTokens: number;
	},
	ts: number,
	stopReason = "stop",
): string {
	return sm.appendMessage({
		role: "assistant",
		content: [{ type: "text", text }],
		api: "anthropic-messages",
		provider: "anthropic",
		model: "claude-sonnet-4-5",
		usage: {
			cacheRead: 0,
			cacheWrite: 0,
			cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
			...usage,
		},
		stopReason,
		timestamp: ts,
	} as never);
}

interface BranchFixture {
	db: ReturnType<typeof createTestDb>;
	sessionId: string;
	sm: SmLike;
	u0Id: string;
	a0Id: string;
	u1Id: string;
}

function makeBranchFixture(
	host: "pi" | "omp",
	ompMod?: typeof omp1812,
	piSessionManager?: SmLike,
): BranchFixture {
	_resetHarnessForTesting();
	const db = createTestDb();
	// createTestDb locks harness to Pi; reset before selecting OMP.
	_resetHarnessForTesting();
	setHarness(host);
	__setPiHarnessKindForTesting(host);
	const sm = (piSessionManager ??
		(host === "pi"
			? SessionManager.inMemory(process.cwd())
			: (ompMod as typeof omp1812).SessionManager.inMemory(
					process.cwd(),
				))) as unknown as SmLike;
	const u0Id = appendUser(sm, "oldest prompt", 1);
	const a0Id = appendAssistant(
		sm,
		"pre-compaction answer",
		{ input: 90_000, output: 2_000, totalTokens: 92_000 },
		2,
	);
	const u1Id = appendUser(sm, "later prompt", 3);
	return { db, sessionId: sm.getSessionId(), sm, u0Id, a0Id, u1Id };
}

function stageMarkerForA0(
	f: BranchFixture,
	tokensBefore: number = STAGED_CHUNK_TOKENS,
): void {
	appendCompartments(f.db, f.sessionId, [
		{
			sequence: 0,
			startMessage: 1,
			endMessage: 2,
			startMessageId: f.u0Id,
			endMessageId: f.a0Id,
			title: "Earlier",
			content: "Earlier summary",
		},
	]);
	setPendingPiCompactionMarkerState(f.db, f.sessionId, {
		firstKeptEntryId: f.u1Id,
		endMessageId: f.a0Id,
		ordinal: 2,
		tokensBefore,
		summary: MARKER_SUMMARY,
		publishedAt: 1,
	});
}

function drainStaged(
	f: BranchFixture,
	extra: Record<string, unknown>,
	appendOverride?: ApplyDeferredPiCompactionMarkerDeps["appendCompaction"],
) {
	const pending = getPendingPiCompactionMarkerState(f.db, f.sessionId);
	if (!pending) throw new Error("expected a staged marker");
	const appendCompaction =
		appendOverride ?? adaptPiAppendCompaction(f.sm as never);
	if (!appendCompaction)
		throw new Error("host appendCompaction could not be adapted");
	const deps = {
		db: f.db,
		readBranchEntries: () => f.sm.getBranch(),
		appendCompaction,
		...extra,
	} as ApplyDeferredPiCompactionMarkerDeps;
	return {
		outcome: applyDeferredPiCompactionMarker(deps, f.sessionId, pending),
		pending,
	};
}

function compactionEntries(sm: SmLike): Array<Record<string, unknown>> {
	return sm
		.getBranch()
		.filter(
			(entry) => (entry as { type?: unknown } | null)?.type === "compaction",
		) as Array<Record<string, unknown>>;
}

function makePostCompactionFixture(
	host: "pi" | "omp",
	withPostCompactionReply: boolean,
	ompMod?: typeof omp1812,
): BranchFixture {
	_resetHarnessForTesting();
	const db = createTestDb();
	_resetHarnessForTesting();
	setHarness(host);
	__setPiHarnessKindForTesting(host);
	const sm = (host === "pi"
		? SessionManager.inMemory(process.cwd())
		: (ompMod as typeof omp1812).SessionManager.inMemory(
				process.cwd(),
			)) as unknown as SmLike;
	const u0Id = appendUser(sm, "pre-compaction prompt", 1);
	const a0Id = appendAssistant(
		sm,
		"pre-compaction answer",
		{ input: 90_000, output: 2_000, totalTokens: 92_000 },
		2,
	);
	if (host === "pi") {
		(
			sm as unknown as { appendCompaction: (...args: never[]) => string }
		).appendCompaction(
			...(["prior summary", u0Id, 92_000, undefined, false] as never[]),
		);
	} else {
		(
			sm as unknown as { appendCompaction: (...args: never[]) => string }
		).appendCompaction(
			...([
				"prior summary",
				undefined,
				u0Id,
				92_000,
				{ fromExtension: false },
			] as never[]),
		);
	}
	const u1Id = appendUser(sm, "first post-compaction prompt", 4);
	let a1Id = "";
	if (withPostCompactionReply) {
		a1Id = appendAssistant(
			sm,
			"post-compaction answer",
			{
				input: 52_000,
				output: 1_000,
				cacheRead: 3_000,
				totalTokens: 56_000,
			},
			5,
		);
	}
	const u2Id = appendUser(sm, "later prompt", 6);
	const endId = withPostCompactionReply ? a1Id : a0Id;
	appendCompartments(db, sm.getSessionId(), [
		{
			sequence: 0,
			startMessage: 1,
			endMessage: 2,
			startMessageId: u0Id,
			endMessageId: endId,
			title: "Prior",
			content: "Prior summary",
		},
	]);
	setPendingPiCompactionMarkerState(db, sm.getSessionId(), {
		firstKeptEntryId: withPostCompactionReply ? u2Id : u1Id,
		endMessageId: endId,
		ordinal: 2,
		tokensBefore: STAGED_CHUNK_TOKENS,
		summary: MARKER_SUMMARY,
		publishedAt: 1,
	});
	return { db, sessionId: sm.getSessionId(), sm, u0Id, a0Id, u1Id };
}

const ompVariants = [
	["Oh My Pi 18.12.3", omp1812],
	["Oh My Pi 19.8.8", omp1988],
] as const;

describe("compaction entry tokensBefore decided at the drain", () => {
	it("stores the Pi host context usage number instead of the staged chunk size", () => {
		const f = makeBranchFixture("pi");
		try {
			stageMarkerForA0(f);
			let hostProbeCalls = 0;
			const { outcome } = drainStaged(f, {
				passContextUsage: { tokens: 141_325 },
				contextUsageLeafId: f.sm.getLeafId?.(),
				getContextUsage: () => {
					hostProbeCalls += 1;
					return { tokens: 999_999 };
				},
			});
			expect(outcome.kind).toBe("applied");
			const entries = compactionEntries(f.sm);
			expect(entries).toHaveLength(1);
			expect(entries[0]?.tokensBefore).toBe(141_325);
			expect(entries[0]?.tokensBefore).not.toBe(STAGED_CHUNK_TOKENS);
			expect(hostProbeCalls).toBe(0);
		} finally {
			closeQuietly(f.db);
		}
	});

	it("stores an older-version staged marker's current host number without changing staged format", () => {
		const f = makeBranchFixture("pi");
		try {
			stageMarkerForA0(f, STAGED_CHUNK_TOKENS);
			const row = f.db
				.prepare(
					"SELECT pending_pi_compaction_marker_state AS raw FROM session_meta WHERE session_id = ?",
				)
				.get(f.sessionId) as { raw?: string | null } | null;
			const rawBlob = JSON.parse(row?.raw ?? "{}") as Record<string, unknown>;
			// Same keys and numeric tokensBefore older versions wrote, so older
			// readers, clone-inheritance and the conditional clear read it unchanged.
			expect(Object.keys(rawBlob).sort()).toEqual([
				"endMessageId",
				"firstKeptEntryId",
				"ordinal",
				"publishedAt",
				"summary",
				"tokensBefore",
			]);
			expect(typeof rawBlob.tokensBefore).toBe("number");
			expect(
				getPendingPiCompactionMarkerState(f.db, f.sessionId),
			).not.toBeNull();

			const { outcome, pending } = drainStaged(f, {
				passContextUsage: { tokens: 188_400 },
				contextUsageLeafId: f.sm.getLeafId?.(),
			});
			expect(outcome.kind).toBe("applied");
			expect(compactionEntries(f.sm)[0]?.tokensBefore).toBe(188_400);
			expect(
				clearPendingPiCompactionMarkerStateIf(
					f.db,
					f.sessionId,
					pending,
					"applied",
				),
			).toBe(true);
			expect(getPendingPiCompactionMarkerState(f.db, f.sessionId)).toBeNull();
		} finally {
			closeQuietly(f.db);
		}
	});

	it("falls back for Pi to the post-compaction branch request size when host usage is null", () => {
		const f = makePostCompactionFixture("pi", true);
		try {
			let hostProbeCalls = 0;
			const { outcome } = drainStaged(f, {
				passContextUsage: { tokens: null },
				contextUsageLeafId: f.sm.getLeafId?.(),
				getContextUsage: () => {
					hostProbeCalls += 1;
					return { tokens: null };
				},
			});
			expect(outcome.kind).toBe("applied");
			const written = compactionEntries(f.sm).at(-1);
			// 52_000 input + 3_000 cacheRead prompt tokens (not output, not 90_000).
			expect(written?.tokensBefore).toBe(55_000);
			expect(hostProbeCalls).toBe(0);

			// A direct caller with no pass reading probes getContextUsage once.
			const direct = makePostCompactionFixture("pi", true);
			try {
				let directProbes = 0;
				const directDrain = drainStaged(direct, {
					getContextUsage: () => {
						directProbes += 1;
						return { tokens: null };
					},
				});
				expect(directDrain.outcome.kind).toBe("applied");
				expect(compactionEntries(direct.sm).at(-1)?.tokensBefore).toBe(55_000);
				expect(directProbes).toBe(1);
			} finally {
				closeQuietly(direct.db);
			}
		} finally {
			closeQuietly(f.db);
		}
	});

	it("stores 0 for Pi when host usage is null and no post-compaction request size is known", () => {
		for (const reading of [{ tokens: null }, { tokens: 0 }] as const) {
			const f = makePostCompactionFixture("pi", false);
			try {
				const { outcome } = drainStaged(f, {
					passContextUsage: reading,
					contextUsageLeafId: f.sm.getLeafId?.(),
				});
				expect(outcome.kind).toBe("applied");
				const written = compactionEntries(f.sm).at(-1);
				expect(written?.tokensBefore).toBe(0);
			} finally {
				closeQuietly(f.db);
			}
		}
	});

	it("asks the host again only when the branch moved since the pass read its size", () => {
		const cases = [
			{ leaf: "an-earlier-entry", stored: 150_000, probes: 1 },
			{ leaf: null, stored: 141_325, probes: 0 },
		];
		for (const { leaf, stored, probes } of cases) {
			const f = makeBranchFixture("pi");
			try {
				stageMarkerForA0(f);
				let hostProbeCalls = 0;
				const { outcome } = drainStaged(f, {
					passContextUsage: { tokens: 141_325 },
					contextUsageLeafId: leaf,
					getContextUsage: () => {
						hostProbeCalls += 1;
						return { tokens: 150_000 };
					},
				});
				expect(outcome.kind).toBe("applied");
				expect(compactionEntries(f.sm)[0]?.tokensBefore).toBe(stored);
				expect(hostProbeCalls).toBe(probes);
			} finally {
				closeQuietly(f.db);
			}
		}
	});

	it("takes the last answered request when the host reports nothing usable", () => {
		const unusable: Array<Record<string, unknown>> = [
			{ passContextUsage: { tokens: 0 } },
			{
				getContextUsage: () => {
					throw new Error("the host has no usage");
				},
			},
		];
		for (const reading of unusable) {
			const f = makePostCompactionFixture("pi", true);
			try {
				// Their usage says nothing about a request the model answered.
				const interrupted = {
					input: 12_000,
					output: 10,
					totalTokens: 12_010,
				};
				appendAssistant(f.sm, "stopped", interrupted, 7, "aborted");
				appendAssistant(f.sm, "failed", interrupted, 8, "error");
				const { outcome } = drainStaged(f, reading);
				expect(outcome.kind).toBe("applied");
				expect(compactionEntries(f.sm).at(-1)?.tokensBefore).toBe(55_000);
			} finally {
				closeQuietly(f.db);
			}
		}
	});

	it("doesn't believe a request size above the model's input limit", () => {
		const f = makePostCompactionFixture("pi", true);
		try {
			const { outcome } = drainStaged(f, {
				passContextUsage: { tokens: null },
				providerInputLimit: 54_999,
			});
			expect(outcome.kind).toBe("applied");
			expect(compactionEntries(f.sm).at(-1)?.tokensBefore).toBe(0);
		} finally {
			closeQuietly(f.db);
		}
	});

	it("stores the recomp marker with the drain-time host number instead of its staged 0", () => {
		const f = makeBranchFixture("pi");
		try {
			appendCompartments(f.db, f.sessionId, [
				{
					sequence: 0,
					startMessage: 1,
					endMessage: 2,
					startMessageId: f.u0Id,
					endMessageId: f.a0Id,
					title: "Rebuilt",
					content: "Rebuilt summary",
				},
			]);
			stagePiRecompMarker({
				db: f.db,
				sessionId: f.sessionId,
				branchEntries: f.sm.getBranch(),
			});
			const staged = getPendingPiCompactionMarkerState(f.db, f.sessionId);
			expect(staged?.tokensBefore).toBe(0);
			if (!staged) throw new Error("recomp marker missing");

			const appendCompaction = adaptPiAppendCompaction(f.sm as never);
			if (!appendCompaction) throw new Error("Pi append not adapted");
			const outcome = applyDeferredPiCompactionMarker(
				{
					db: f.db,
					appendCompaction,
					readBranchEntries: () => f.sm.getBranch(),
					...({
						passContextUsage: { tokens: 98_765 },
						contextUsageLeafId: f.sm.getLeafId?.(),
					} as Record<string, unknown>),
				} as ApplyDeferredPiCompactionMarkerDeps,
				f.sessionId,
				staged,
			);
			expect(outcome.kind).toBe("applied");
			expect(compactionEntries(f.sm)).toHaveLength(1);
			expect(compactionEntries(f.sm)[0]?.tokensBefore).toBe(98_765);
			expect(
				clearPendingPiCompactionMarkerStateIf(
					f.db,
					f.sessionId,
					staged,
					"applied",
				),
			).toBe(true);
		} finally {
			clearContextHandlerSession(f.sessionId);
			closeQuietly(f.db);
		}
	});

	it("does not call getContextUsage or buildSessionProjection again when the pass supplies its reading", async () => {
		const pi1110Pkg = "pi-coding-agent-1110";
		const pi1110Mod = await import(pi1110Pkg);
		const sm1110 = pi1110Mod.SessionManager.inMemory(
			process.cwd(),
		) as unknown as SmLike;
		const f = makeBranchFixture("pi", undefined, sm1110);
		try {
			// 20,000-entry branch: a drain that rebuilt the projection or walked
			// every message would show up in the call counts below.
			for (let i = 4; i <= 20_000; i++) {
				if (i % 2 === 0) appendUser(f.sm, `filler prompt ${i}`, i);
				else
					appendAssistant(
						f.sm,
						`filler answer ${i}`,
						{ input: 100_000, output: 100, totalTokens: 100_100 },
						i,
					);
			}
			const keptId = appendUser(f.sm, "tail prompt", 20_001);
			stageMarkerAfterPriorCompaction(
				f,
				keptId,
				f.u0Id,
				1,
				STAGED_CHUNK_TOKENS,
			);
			const smWithSpies = f.sm as unknown as {
				buildSessionProjection: () => unknown;
				getBranch: () => unknown[];
			};
			let projectionCalls = 0;
			let branchReads = 0;
			const origProjection =
				smWithSpies.buildSessionProjection.bind(smWithSpies);
			const origGetBranch = smWithSpies.getBranch.bind(smWithSpies);
			smWithSpies.buildSessionProjection = () => {
				projectionCalls += 1;
				return origProjection();
			};
			smWithSpies.getBranch = () => {
				branchReads += 1;
				return origGetBranch();
			};
			let usageCalls = 0;
			const appendCalls: unknown[][] = [];
			const { outcome } = drainStaged(
				f,
				{
					passContextUsage: { tokens: 177_777 },
					contextUsageLeafId: f.sm.getLeafId?.(),
					getContextUsage: () => {
						usageCalls += 1;
						return { tokens: 177_777 };
					},
				},
				(...args) => {
					appendCalls.push(args);
					return "compact-20k";
				},
			);
			expect(outcome.kind).toBe("applied");
			expect(appendCalls[0]?.[2]).toBe(177_777);
			expect(usageCalls).toBe(0);
			expect(projectionCalls).toBe(0);
			// One branch read for the drain's placement and boundary checks.
			expect(branchReads).toBe(1);
		} finally {
			closeQuietly(f.db);
		}
	});
});

function stageMarkerAfterPriorCompaction(
	f: BranchFixture,
	keptId: string,
	endId: string,
	ordinal: number,
	tokensBefore = STAGED_CHUNK_TOKENS,
): void {
	appendCompartments(f.db, f.sessionId, [
		{
			sequence: 0,
			startMessage: 1,
			endMessage: ordinal,
			startMessageId: endId,
			endMessageId: endId,
			title: "Old",
			content: "Old summary",
		},
	]);
	setPendingPiCompactionMarkerState(f.db, f.sessionId, {
		firstKeptEntryId: keptId,
		endMessageId: endId,
		ordinal,
		tokensBefore,
		summary: MARKER_SUMMARY,
		publishedAt: 1,
	});
}

describe("Oh My Pi drain tokensBefore rules on real OMP SessionManager", () => {
	for (const [label, ompMod] of ompVariants) {
		it(`stores the ${label} host context usage number through the OMP appendCompaction binding`, () => {
			const f = makeBranchFixture("omp", ompMod);
			try {
				stageMarkerForA0(f);
				const { outcome } = drainStaged(f, {
					passContextUsage: { tokens: 119_500 },
					contextUsageLeafId: f.sm.getLeafId?.(),
					getContextUsage: () => ({ tokens: 999_999 }),
				});
				expect(outcome.kind).toBe("applied");
				const entries = compactionEntries(f.sm);
				expect(entries).toHaveLength(1);
				expect(entries[0]?.tokensBefore).toBe(119_500);
				expect(entries[0]?.fromExtension).toBe(true);
				expect(entries[0]?.details).toMatchObject({
					source: "magic-context",
				});
			} finally {
				closeQuietly(f.db);
			}
		});

		it(`keeps a ${label} older-version staged marker readable and writes the drain-time number`, () => {
			const f = makeBranchFixture("omp", ompMod);
			try {
				stageMarkerForA0(f, STAGED_CHUNK_TOKENS);
				const row = f.db
					.prepare(
						"SELECT pending_pi_compaction_marker_state AS raw FROM session_meta WHERE session_id = ?",
					)
					.get(f.sessionId) as { raw?: string | null } | null;
				const rawBlob = JSON.parse(row?.raw ?? "{}") as Record<string, unknown>;
				expect(typeof rawBlob.tokensBefore).toBe("number");
				expect(Object.keys(rawBlob)).toHaveLength(6);
				expect(
					getPendingPiCompactionMarkerState(f.db, f.sessionId),
				).not.toBeNull();

				const { outcome, pending } = drainStaged(f, {
					passContextUsage: { tokens: 133_700 },
					contextUsageLeafId: f.sm.getLeafId?.(),
				});
				expect(outcome.kind).toBe("applied");
				expect(compactionEntries(f.sm)[0]?.tokensBefore).toBe(133_700);
				expect(
					clearPendingPiCompactionMarkerStateIf(
						f.db,
						f.sessionId,
						pending,
						"applied",
					),
				).toBe(true);
			} finally {
				closeQuietly(f.db);
			}
		});

		it(`falls back for ${label} to the post-compaction branch request size when host usage is null`, () => {
			const f = makePostCompactionFixture("omp", true, ompMod);
			try {
				const { outcome } = drainStaged(f, {
					passContextUsage: { tokens: null },
					contextUsageLeafId: f.sm.getLeafId?.(),
				});
				expect(outcome.kind).toBe("applied");
				expect(compactionEntries(f.sm).at(-1)?.tokensBefore).toBe(55_000);
			} finally {
				closeQuietly(f.db);
			}
		});

		it(`stores 0 for ${label} when nothing post-compaction is known rather than the chunk size`, () => {
			for (const reading of [{ tokens: null }, { tokens: 0 }] as const) {
				const f = makePostCompactionFixture("omp", false, ompMod);
				try {
					const { outcome } = drainStaged(f, {
						passContextUsage: reading,
						contextUsageLeafId: f.sm.getLeafId?.(),
					});
					expect(outcome.kind).toBe("applied");
					expect(compactionEntries(f.sm).at(-1)?.tokensBefore).toBe(0);
				} finally {
					closeQuietly(f.db);
				}
			}
		});

		it(`writes the ${label} recomp marker with drain-time size instead of its staged 0`, () => {
			const f = makeBranchFixture("omp", ompMod);
			try {
				appendCompartments(f.db, f.sessionId, [
					{
						sequence: 0,
						startMessage: 1,
						endMessage: 2,
						startMessageId: f.u0Id,
						endMessageId: f.a0Id,
						title: "Rebuilt",
						content: "Rebuilt summary",
					},
				]);
				stagePiRecompMarker({
					db: f.db,
					sessionId: f.sessionId,
					branchEntries: f.sm.getBranch(),
				});
				const staged = getPendingPiCompactionMarkerState(f.db, f.sessionId);
				expect(staged?.tokensBefore).toBe(0);
				if (!staged) throw new Error("recomp marker missing");

				const appendCompaction = adaptPiAppendCompaction(f.sm as never);
				if (!appendCompaction)
					throw new Error("OMP appendCompaction not adapted");
				const outcome = applyDeferredPiCompactionMarker(
					{
						db: f.db,
						appendCompaction,
						readBranchEntries: () => f.sm.getBranch(),
						passContextUsage: { tokens: 87_654 },
						contextUsageLeafId: f.sm.getLeafId?.(),
					} as ApplyDeferredPiCompactionMarkerDeps,
					f.sessionId,
					staged,
				);
				expect(outcome.kind).toBe("applied");
				expect(compactionEntries(f.sm)).toHaveLength(1);
				expect(compactionEntries(f.sm)[0]?.tokensBefore).toBe(87_654);
			} finally {
				clearContextHandlerSession(f.sessionId);
				closeQuietly(f.db);
			}
		});
	}
});

function scriptedAssistantStream(
	model: { api: string; provider: string; id: string },
	input: number,
	output: number,
) {
	const message = {
		role: "assistant" as const,
		content: [] as Array<{ type: "text"; text: string }>,
		api: model.api,
		provider: model.provider,
		model: model.id,
		usage: {
			input,
			output,
			cacheRead: 0,
			cacheWrite: 0,
			totalTokens: input + output,
			cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
		},
		stopReason: "stop" as const,
		timestamp: Date.now(),
	};
	async function* events() {
		yield { type: "start", partial: message };
		message.content.push({ type: "text", text: "" });
		yield { type: "text_start", contentIndex: 0, partial: message };
		yield {
			type: "text_delta",
			contentIndex: 0,
			delta: "scripted reply",
			partial: message,
		};
		message.content[0].text = "scripted reply";
		yield {
			type: "text_end",
			contentIndex: 0,
			content: "scripted reply",
			partial: message,
		};
		yield { type: "done", reason: "stop", message };
	}
	return Object.assign(events(), { result: async () => message });
}

const piHostVariants = [
	["0.87.1", "pi-coding-agent-087"],
	["1.11.0", "pi-coding-agent-1110"],
] as const;

describe("compaction tokensBefore with real host AgentSession usage and prepareCompaction", () => {
	for (const [version, pkgAlias] of piHostVariants) {
		it(`stores what Pi ${version} getContextUsage and prepareCompaction report for the drain branch, and still strips the summary`, async () => {
			const restoreTz = useInProcessHostTimeZone();
			const agentDir = join(hostRoot, `pi-agent-${version}`);
			const cwd = join(hostRoot, `pi-cwd-${version}`);
			mkdirSync(agentDir, { recursive: true });
			mkdirSync(cwd, { recursive: true });
			const previousAgentDir = process.env.PI_CODING_AGENT_DIR;
			const previousOffline = process.env.PI_OFFLINE;
			process.env.PI_CODING_AGENT_DIR = agentDir;
			process.env.PI_OFFLINE = "1";
			__setPiHarnessKindForTesting("pi");
			_resetHarnessForTesting();
			setHarness("pi");
			let session:
				| { dispose(): void; prompt(text: string): Promise<unknown> }
				| undefined;
			const db = createTestDb();
			try {
				const pi = await import(pkgAlias);
				const settingsManager = pi.SettingsManager.inMemory({
					compaction: {
						enabled: true,
						keepRecentTokens: 1,
						reserveTokens: 16_384,
					},
				});
				const modelRuntime = await pi.ModelRuntime.create({
					authPath: join(agentDir, "auth.json"),
					modelsPath: join(agentDir, "models.json"),
					allowModelNetwork: false,
				});
				await modelRuntime.setRuntimeApiKey("anthropic", "test-key");
				const model =
					modelRuntime.getModel("anthropic", "claude-sonnet-4-5") ??
					modelRuntime
						.getModels("anthropic")
						.find(
							(m: { contextWindow?: number }) =>
								(m.contextWindow ?? 0) >= 100_000,
						);
				if (!model) throw new Error("Pi model missing");
				const resourceLoader = new pi.DefaultResourceLoader({
					cwd,
					agentDir,
					settingsManager,
					noExtensions: true,
					noSkills: true,
					noPromptTemplates: true,
					noThemes: true,
					noContextFiles: true,
					extensionFactories: [],
				});
				await resourceLoader.reload();
				const sm = pi.SessionManager.inMemory(cwd);
				const created = await pi.createAgentSession({
					cwd,
					agentDir,
					model,
					thinkingLevel: "off",
					modelRuntime,
					resourceLoader,
					noTools: "all",
					sessionManager: sm,
					settingsManager,
				});
				session = created.session;
				const sessionId = sm.getSessionId();
				created.session.agent.streamFunction = (async () =>
					scriptedAssistantStream(model, 138_000, 1_325)) as never;
				await created.session.prompt("first real prompt");
				const branchBeforeTail = sm.getBranch() as Array<{
					id: string;
					type: string;
					message?: { role?: string };
				}>;
				const a1 = branchBeforeTail
					.filter(
						(entry) =>
							entry.type === "message" && entry.message?.role === "assistant",
					)
					.at(-1);
				if (!a1) throw new Error("real Pi reply missing");
				const a1Id = a1.id;
				const tailId = sm.appendMessage(
					userMessage("live tail prompt", Date.now() + 5_000) as never,
				);

				// Both host getters run on the branch as it stands before our entry.
				const usage = created.session.getContextUsage() as
					| { tokens: number | null }
					| undefined;
				const compactionUrl = new URL(
					"./core/compaction/compaction.js",
					import.meta.resolve(pkgAlias),
				).href;
				const { prepareCompaction } = await import(compactionUrl);
				const prep = prepareCompaction(
					sm.getBranch(),
					settingsManager.getCompactionSettings(model),
				);
				expect(usage?.tokens).toEqual(expect.any(Number));
				expect(usage?.tokens ?? 0).toBeGreaterThan(0);
				expect(usage?.tokens).toBe(prep?.tokensBefore);
				expect(usage?.tokens).not.toBe(STAGED_CHUNK_TOKENS);

				appendCompartments(db, sessionId, [
					{
						sequence: 0,
						startMessage: 1,
						endMessage: 2,
						startMessageId: branchBeforeTail[0]?.id ?? "",
						endMessageId: a1Id,
						title: "Pi real history",
						content: "Pi real summary",
					},
				]);
				const pending = {
					firstKeptEntryId: tailId,
					endMessageId: a1Id,
					ordinal: 2,
					tokensBefore: STAGED_CHUNK_TOKENS,
					summary: MARKER_SUMMARY,
					publishedAt: Date.now(),
				};
				setPendingPiCompactionMarkerState(db, sessionId, pending);

				const appendCompaction = adaptPiAppendCompaction(sm);
				if (!appendCompaction) throw new Error("Pi append not adapted");
				const outcome = applyDeferredPiCompactionMarker(
					{
						db,
						readBranchEntries: () => sm.getBranch(),
						appendCompaction,
						// Pass-held reading of the same host usage probe.
						passContextUsage: { tokens: usage?.tokens ?? null },
						contextUsageLeafId: sm.getLeafId(),
					} as ApplyDeferredPiCompactionMarkerDeps,
					sessionId,
					pending,
				);
				expect(outcome.kind).toBe("applied");
				const compaction = (
					sm.getBranch() as Array<Record<string, unknown>>
				).find((entry) => entry.type === "compaction");
				expect(compaction?.tokensBefore).toBe(usage?.tokens);
				expect(compaction?.tokensBefore).not.toBe(STAGED_CHUNK_TOKENS);

				// Pi builds compactionSummary.tokensBefore from entry.tokensBefore;
				// MC's stripper still matches and removes it before any request.
				const projected = sm.buildSessionContext().messages as Array<{
					role?: string;
					tokensBefore?: number;
				}>;
				const summaryIndex = projected.findIndex(
					(message) => message.role === "compactionSummary",
				);
				expect(summaryIndex).toBeGreaterThanOrEqual(0);
				expect(projected[summaryIndex]?.tokensBefore).toBe(
					compaction?.tokensBefore,
				);
				const ids = projected.map((_, index) =>
					index === summaryIndex ? undefined : `id-${index}`,
				);
				expect(
					contextHandlerInternals.stripMcOwnedPiCompactionSummary(
						projected as never,
						ids,
						sm.getBranch(),
					),
				).toBe(true);
				expect(
					projected.some((message) => message.role === "compactionSummary"),
				).toBe(false);
			} finally {
				session?.dispose();
				closeQuietly(db);
				if (previousAgentDir === undefined)
					delete process.env.PI_CODING_AGENT_DIR;
				else process.env.PI_CODING_AGENT_DIR = previousAgentDir;
				if (previousOffline === undefined) delete process.env.PI_OFFLINE;
				else process.env.PI_OFFLINE = previousOffline;
				restoreTz();
			}
		});
	}

	for (const [label, ompMod] of [
		["18.12.3", omp1812],
		["19.8.8", omp1988],
	] as const) {
		it(`stores the real Oh My Pi ${label} session.getContextUsage().tokens through the OMP compaction path`, async () => {
			const restoreTz = useInProcessHostTimeZone();
			const agentDir = join(hostRoot, `omp-agent-${label}`);
			const cwd = join(hostRoot, `omp-cwd-${label}`);
			mkdirSync(agentDir, { recursive: true });
			mkdirSync(cwd, { recursive: true });
			const db = createTestDb();
			_resetHarnessForTesting();
			setHarness("omp");
			__setPiHarnessKindForTesting("omp");
			let session: { dispose(): Promise<void> } | undefined;
			try {
				const settings = ompMod.Settings.isolated({});
				const authStorage = await ompMod.discoverAuthStorage(agentDir, {
					settings,
					cwd,
				});
				const modelRegistry = new ompMod.ModelRegistry(
					authStorage,
					join(agentDir, "models.yml"),
					{ settings },
				);
				const model = modelRegistry.find("anthropic", "claude-sonnet-4-5");
				if (!model) throw new Error("OMP model missing");
				const sm = ompMod.SessionManager.inMemory(cwd);
				const created = await ompMod.createAgentSession({
					cwd,
					agentDir,
					model,
					authStorage,
					modelRegistry,
					settings,
					sessionManager: sm,
					extensions: [],
					disableExtensionDiscovery: true,
					enableMCP: false,
					enableLsp: false,
					hasUI: false,
					skills: [],
					rules: [],
					contextFiles: [],
					promptTemplates: [],
					toolNames: [],
				});
				session = created.session;
				created.session.agent.streamFn = async () =>
					scriptedAssistantStream(model, 119_000, 2_500);
				await created.session.prompt("hello from omp");
				const branch = sm.getBranch() as Array<{
					id: string;
					type: string;
					message?: { role?: string };
				}>;
				const firstUserId = branch.find(
					(entry) => entry.type === "message" && entry.message?.role === "user",
				)?.id;
				const lastAssistantId = branch
					.filter(
						(entry) =>
							entry.type === "message" && entry.message?.role === "assistant",
					)
					.at(-1)?.id;
				if (!firstUserId || !lastAssistantId)
					throw new Error("OMP prompt/reply entries missing");
				const tailId = sm.appendMessage({
					role: "user",
					content: "omp live tail",
					timestamp: Date.now() + 5_000,
				} as never);
				const sessionId = sm.getSessionId();
				const usage = created.session.getContextUsage() as
					| { tokens: number }
					| undefined;
				expect(typeof usage?.tokens).toBe("number");
				expect(usage?.tokens ?? 0).toBeGreaterThan(0);
				expect(usage?.tokens).not.toBe(STAGED_CHUNK_TOKENS);

				appendCompartments(db, sessionId, [
					{
						sequence: 0,
						startMessage: 1,
						endMessage: 2,
						startMessageId: firstUserId,
						endMessageId: lastAssistantId,
						title: "OMP history",
						content: "OMP summary",
					},
				]);
				const pending = {
					firstKeptEntryId: tailId,
					endMessageId: lastAssistantId,
					ordinal: 2,
					tokensBefore: STAGED_CHUNK_TOKENS,
					summary: MARKER_SUMMARY,
					publishedAt: Date.now(),
				};
				setPendingPiCompactionMarkerState(db, sessionId, pending);
				const appendCompaction = adaptPiAppendCompaction(sm);
				if (!appendCompaction)
					throw new Error("OMP appendCompaction not adapted");
				const outcome = applyDeferredPiCompactionMarker(
					{
						db,
						readBranchEntries: () => sm.getBranch(),
						appendCompaction,
						passContextUsage: { tokens: usage?.tokens ?? null },
						contextUsageLeafId: sm.getLeafId(),
					} as ApplyDeferredPiCompactionMarkerDeps,
					sessionId,
					pending,
				);
				expect(outcome.kind).toBe("applied");
				const compaction = (
					sm.getBranch() as Array<Record<string, unknown>>
				).find((entry) => entry.type === "compaction");
				expect(compaction?.tokensBefore).toBe(usage?.tokens);
				expect(compaction?.fromExtension).toBe(true);
			} finally {
				await session?.dispose();
				closeQuietly(db);
				restoreTz();
			}
		});
	}
});

function entryIdAt(ids: readonly string[], index: number): string {
	const id = ids[index];
	if (!id) throw new Error(`missing fixture entry id at ${index}`);
	return id;
}

describe("Pi context handler pass passes its host usage reading to the drain", () => {
	for (const branchMoves of [false, true]) {
		it(
			branchMoves
				? "asks the host again when another extension adds an entry during the pass"
				: "stores the pass's host usage number on the compaction entry without a second getContextUsage probe and keeps requests free of the summary",
			() => storesTheSizeOfThePass(branchMoves),
		);
	}

	async function storesTheSizeOfThePass(branchMoves: boolean): Promise<void> {
		_resetHarnessForTesting();
		setHarness("pi");
		__setPiHarnessKindForTesting("pi");
		const restoreTz = useInProcessHostTimeZone();
		const sessionDir = join(hostRoot, `handler-pi-${crypto.randomUUID()}`);
		mkdirSync(sessionDir, { recursive: true });
		const sm = SessionManager.create(process.cwd(), sessionDir);
		const ids: string[] = [];
		const baseTimestamp = Date.UTC(2026, 0, 1);
		for (let ordinal = 1; ordinal <= 320; ordinal += 1) {
			const timestamp = baseTimestamp + ordinal * 10 * 60_000;
			const message =
				ordinal % 2 === 0
					? {
							role: "assistant",
							content: [
								{ type: "text", text: `answer ${ordinal} ${"a".repeat(420)}` },
							],
							api: "anthropic-messages",
							provider: "anthropic",
							model: "claude-sonnet-4-5",
							usage: {
								input: 70_000,
								output: 200,
								cacheRead: 0,
								cacheWrite: 0,
								totalTokens: 70_200,
								cost: {
									input: 0,
									output: 0,
									cacheRead: 0,
									cacheWrite: 0,
									total: 0,
								},
							},
							stopReason: "stop",
							timestamp,
						}
					: {
							role: "user",
							content: `question ${ordinal} ${"u".repeat(420)}`,
							timestamp,
						};
			ids.push(sm.appendMessage(message as never));
		}
		const db = createTestDb();
		const sessionId = sm.getSessionId();
		try {
			appendCompartments(db, sessionId, [
				{
					sequence: 0,
					startMessage: 1,
					endMessage: 255,
					startMessageId: entryIdAt(ids, 0),
					endMessageId: entryIdAt(ids, 254),
					title: "Baseline",
					content: "Baseline history",
				},
			]);
			updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });

			const fake = createFakePi();
			registerPiContextHandler(fake.pi as never, {
				db,
				protectedTags: 0,
				scheduler: { executeThresholdPercentage: 65 },
				injection: {
					injectionBudgetTokens: 10_000,
					temporalAwareness: true,
				},
			});
			const handler = fake.handlers.get("context") as (
				event: { messages: unknown[] },
				ctx: unknown,
			) => Promise<{ messages: unknown[] }>;

			let usageCalls = 0;
			let baselineUsageCalls = Number.POSITIVE_INFINITY;
			const makeCtx = () => ({
				cwd: process.cwd(),
				hasUI: false,
				signal: new AbortController().signal,
				ui: { notify: () => undefined },
				model: {
					provider: "anthropic",
					id: "claude-sonnet-4-5",
					contextWindow: 200_000,
				},
				sessionManager: sm,
				getContextUsage: () => {
					usageCalls += 1;
					const tokens = usageCalls > baselineUsageCalls ? 150_000 : 141_325;
					return { tokens, percent: tokens / 2_000, contextWindow: 200_000 };
				},
			});

			const baselineInput = structuredClone(
				sm.buildSessionContext().messages,
			) as unknown[];
			const baseline = await handler(
				{ messages: baselineInput },
				makeCtx() as never,
			);
			expect(baseline.messages.length).toBeGreaterThan(0);
			baselineUsageCalls = usageCalls;
			usageCalls = 0;
			if (branchMoves) {
				const getLeafId = sm.getLeafId.bind(sm);
				sm.getLeafId = () => {
					const leafId = getLeafId();
					// The pass reads the leaf right after the usage; only then does the
					// branch move.
					if (usageCalls === baselineUsageCalls) {
						sm.getLeafId = getLeafId;
						sm.appendCustomEntry("another-extension", {});
					}
					return leafId;
				};
			}

			appendCompartments(db, sessionId, [
				{
					sequence: 1,
					startMessage: 256,
					endMessage: 307,
					startMessageId: entryIdAt(ids, 255),
					endMessageId: entryIdAt(ids, 306),
					title: "Published history",
					content: `Published body ${"c".repeat(2_450)}`,
				},
			]);
			setPendingPiCompactionMarkerState(db, sessionId, {
				firstKeptEntryId: entryIdAt(ids, 307),
				endMessageId: entryIdAt(ids, 306),
				ordinal: 307,
				tokensBefore: STAGED_CHUNK_TOKENS,
				summary: MARKER_SUMMARY,
				publishedAt: Date.now(),
			});
			signalPiDeferredHistoryRefresh(sessionId);
			signalPiDeferredMaterialization(sessionId);
			updateSessionMeta(db, sessionId, {
				lastResponseTime: Date.now(),
				cacheTtl: "59m",
				lastContextPercentage: 70,
				lastInputTokens: 141_325,
			});

			const drainInput = structuredClone(
				sm.buildSessionContext().messages,
			) as unknown[];
			const drained = await handler(
				{ messages: drainInput },
				makeCtx() as never,
			);
			expect(drained.messages.length).toBeGreaterThan(0);
			const compactions = sm
				.getBranch()
				.filter((entry) => entry.type === "compaction");
			expect(compactions).toHaveLength(1);
			expect(compactions[0]?.tokensBefore).toBe(
				branchMoves ? 150_000 : 141_325,
			);
			// One usage read at pass start, which the drain reuses unless the branch moved.
			expect(usageCalls).toBe(baselineUsageCalls + (branchMoves ? 1 : 0));

			// Next request replays without the native compaction summary bytes.
			sm.appendMessage(
				userMessage("follow-up turn", baseTimestamp + 999_000) as never,
			);
			const nextInput = structuredClone(
				sm.buildSessionContext().messages,
			) as unknown[];
			const nextPass = await handler(
				{ messages: nextInput },
				makeCtx() as never,
			);
			expect(
				nextPass.messages.some(
					(message) =>
						(message as { role?: string }).role === "compactionSummary",
				),
			).toBe(false);
			expect(JSON.stringify(nextPass.messages)).not.toContain(MARKER_SUMMARY);
			expect(JSON.stringify(nextPass.messages)).not.toContain("141325");
		} finally {
			clearContextHandlerSession(sessionId);
			closeQuietly(db);
			restoreTz();
		}
	}
});
