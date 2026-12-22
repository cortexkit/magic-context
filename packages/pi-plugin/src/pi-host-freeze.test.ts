import { afterAll, expect, spyOn, test } from "bun:test";
import { mkdirSync } from "node:fs";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { appendCompartments } from "@magic-context/core/features/magic-context/compartment-storage";
import * as embeddingModule from "@magic-context/core/features/magic-context/memory/embedding";
import * as identityModule from "@magic-context/core/features/magic-context/memory/project-identity";
import {
	appendAutoSearchHintDecision,
	getAutoSearchHintDecisions,
	getPendingPiCompactionMarkerState,
	setPendingPiCompactionMarkerState,
} from "@magic-context/core/features/magic-context/storage";
import { replayHint } from "@magic-context/core/hooks/magic-context/auto-search-replay.fixture";
import { autoSearchTestSnapshot } from "@magic-context/core/hooks/magic-context/auto-search-snapshot.fixture";
import * as searchModule from "@magic-context/core/hooks/magic-context/auto-search-worker-client";
import {
	clearUnpublishedAutoSearchNoHints,
	rememberUnpublishedAutoSearchNoHint,
} from "@magic-context/core/shared/auto-search-lifecycle";
import { closeQuietly } from "@magic-context/core/shared/sqlite-helpers";
import { startSqliteRetryClock } from "../../plugin/src/shared/sqlite-busy-test-support";
import { createTestTempDirFromPath } from "../../plugin/src/shared/test-temp-dir";
import { pinOmpLoggerFiles } from "./__tests__/omp-log-files";
import {
	__test,
	clearContextHandlerSession,
	registerPiContextHandler,
	signalPiDeferredHistoryRefresh,
	signalPiPendingMaterialization,
} from "./context-handler";
import { injectM0M1Pi } from "./inject-compartments-pi";
import { __setPiHarnessKindForTesting } from "./pi-harness-kind";
import * as historianWait from "./pi-historian-turn-wait";
import {
	assistantMessage,
	createTestDb,
	fakeContext,
	userMessage,
} from "./test-utils.test";

// The hosts' own dispatchers decide whether a late result is still used, so
// the passes below run inside them, on a clock that only the test moves.
const parent = join(tmpdir(), "magic-context");
mkdirSync(parent, { recursive: true });
const root = createTestTempDirFromPath(join(parent, "host-freeze-"));
const saved = new Map<string, string | undefined>();
for (const key of [
	"HOME",
	"XDG_CONFIG_HOME",
	"XDG_DATA_HOME",
	"XDG_CACHE_HOME",
	"XDG_STATE_HOME",
	"PI_CODING_AGENT_DIR",
	"OMP_CODING_AGENT_DIR",
	"MAGIC_CONTEXT_STORAGE_DIR",
]) {
	saved.set(key, process.env[key]);
	process.env[key] = join(root, key);
	mkdirSync(process.env[key], { recursive: true });
}
await pinOmpLoggerFiles(root, ["omp-coding-agent-18220"]);
const ompRoot = createRequire(import.meta.url)
	.resolve("omp-coding-agent-18220/package.json")
	.slice(0, -"package.json".length);
const { ExtensionRunner: OmpRunner } = await import(
	`${ompRoot}src/extensibility/extensions/runner.ts`
);
const { ExtensionRunner: PiRunner } = await import(
	new URL(
		"./core/extensions/runner.js",
		import.meta.resolve("@earendil-works/pi-coding-agent"),
	).href
);
afterAll(() => {
	for (const [key, value] of saved)
		if (value === undefined) delete process.env[key];
		else process.env[key] = value;
});

const prompt = "Which file configures the historian cache wiring?";

interface Options {
	/** How long the host's appendCompaction blocks. */
	hostMs: number;
	/** Our own synchronous work before the marker step. */
	ownMsBefore?: number;
	/** Our own synchronous work after the host call, before the row is cleared. */
	ownMsAfter?: number;
	autoSearch?: boolean;
	savedHint?: string;
	/** This turn was already sent without a hint; saving that decision failed. */
	servedWithoutHint?: boolean;
	/** A headless request that can't fit the window, with a summary running. */
	overWindow?: boolean;
}

async function runPass(kind: "omp" | "pi", options: Options) {
	const sessionId = `host-freeze-${kind}`;
	const db = createTestDb();
	__setPiHarnessKindForTesting(kind);
	const clock = startSqliteRetryClock();
	const restores: (() => void)[] = [];
	try {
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
		if (options.servedWithoutHint)
			rememberUnpublishedAutoSearchNoHint(sessionId, "entry-3", "timeout");
		restores.push(() => clearUnpublishedAutoSearchNoHints(sessionId));
		if (options.savedHint)
			appendAutoSearchHintDecision(db, sessionId, {
				messageId: "entry-3",
				decision: "hint",
				text: options.savedHint,
			});

		const handlers = new Map<string, ((...args: never[]) => unknown)[]>();
		let pipelineRuns = 0;
		let ownMsBefore = options.ownMsBefore ?? 0;
		__test.setPipelineResultObserverForTests(() => {
			pipelineRuns++;
		});
		restores.push(() => __test.setPipelineResultObserverForTests(undefined));
		restores.push(
			__test.setInjectM0M1PiForTests((...args) => {
				clock.elapse(ownMsBefore);
				ownMsBefore = 0;
				return injectM0M1Pi(...args);
			}),
		);
		registerPiContextHandler(
			{
				on: (name: string, handler: (...args: never[]) => unknown) =>
					handlers.set(name, [handler]),
				registerCommand() {},
				sendUserMessage() {},
				appendEntry() {},
				getAllTools: () => [],
			} as never,
			{
				db,
				protectedTags: 0,
				injection: { injectionBudgetTokens: 10_000 },
				...(options.autoSearch
					? {
							autoSearch: {
								enabled: true,
								scoreThreshold: 0.1,
								minPromptChars: 5,
							},
						}
					: {}),
				...(options.overWindow
					? {
							historian: {
								runner: {} as never,
								model: "test/model",
								historianChunkTokens: 20_000,
								executeThresholdPercentage: 65,
								protectedTags: 0,
							},
						}
					: {}),
			},
		);
		if (options.overWindow)
			restores.push(
				__test.setInFlightHistorianForTests(sessionId, Promise.resolve()),
			);
		const search = spyOn(searchModule, "searchAutoHint").mockResolvedValue([
			replayHint,
		]);
		const snapshot = spyOn(
			embeddingModule,
			"getProjectEmbeddingSnapshot",
		).mockImplementation((project) => autoSearchTestSnapshot(project));
		const identity = spyOn(
			identityModule,
			"resolveProjectIdentityForSession",
		).mockReturnValue("git:host-freeze");
		const historianJoin = spyOn(historianWait, "waitForPiHistorianInTurn");
		restores.push(
			() => search.mockRestore(),
			() => snapshot.mockRestore(),
			() => identity.mockRestore(),
			() => historianJoin.mockRestore(),
		);

		const messages = [
			userMessage("first", 1),
			assistantMessage("second", 2),
			userMessage(options.overWindow ? "word ".repeat(100_000) : prompt, 3),
		];
		const window = options.overWindow ? 50_000 : 100_000;
		const base = fakeContext(
			sessionId,
			process.cwd(),
			["entry-1", "entry-2", "entry-3"],
			messages,
		);
		const branch: unknown[] = base.sessionManager.getBranch();
		let appends = 0;
		let ownMsAfter = 0;
		const append = (firstKeptEntryId: string, details: unknown) => {
			appends++;
			clock.elapse(options.hostMs);
			branch.push({
				type: "compaction",
				id: "marker",
				firstKeptEntryId,
				details,
			});
			ownMsAfter = options.ownMsAfter ?? 0;
			return "marker";
		};
		const notices: string[] = [];
		const controller = new AbortController();
		const ctx = {
			...base,
			hasUI: !options.overWindow,
			signal: controller.signal,
			abort: () => controller.abort(),
			isIdle: () => false,
			ui: { notify: (text: string) => notices.push(text) },
			model: { provider: "mock", id: "mock", contextWindow: window },
			getSystemPrompt: () => "You are helpful.",
			getContextUsage: () => ({
				tokens: window * 0.9,
				percent: 90,
				contextWindow: window,
			}),
			sessionManager: {
				...base.sessionManager,
				getBranch: () => {
					clock.elapse(ownMsAfter);
					ownMsAfter = 0;
					return branch;
				},
				getEntry: (id: string) =>
					branch.find((entry) => (entry as { id?: string }).id === id),
				// The adapter tells the hosts' signatures apart by parameter count.
				appendCompaction:
					kind === "omp"
						? (
								_summary: string,
								_short: undefined,
								kept: string,
								_tokens: number,
								extra: { details?: unknown } = {},
							) => append(kept, extra.details)
						: (
								_summary: string,
								kept: string,
								_tokens: number,
								details: unknown,
								_fromHook: boolean,
							) => append(kept, details),
			},
		};
		const Runner = kind === "omp" ? OmpRunner : PiRunner;
		const runner = new Runner(
			[{ path: "magic-context", handlers }],
			{},
			root,
			{},
			{},
		);
		runner.createContext = () => ctx;
		const hostErrors: string[] = [];
		runner.onError((error: { error: string }) => hostErrors.push(error.error));

		let settled = false;
		const pass = (runner.emitContext(messages) as Promise<unknown[]>).finally(
			() => {
				settled = true;
			},
		);
		void pass.catch(() => {});
		// Each turn of the real event loop also fires the timers that are due,
		// which is when a host's overdue timer beats a handler that still waits.
		for (let turn = 0; !settled && turn < 2_000; turn++) {
			await new Promise<void>((done) => setImmediate(done));
			await clock.advance(0);
		}
		return {
			text: JSON.stringify(await pass),
			notices,
			hostErrors,
			aborted: controller.signal.aborted,
			appends,
			pipelineRuns,
			searches: search.mock.calls.length,
			historianJoins: historianJoin.mock.calls.length,
			markerWaiting: getPendingPiCompactionMarkerState(db, sessionId) !== null,
			decisions: getAutoSearchHintDecisions(db, sessionId),
		};
	} finally {
		for (const restore of restores.reverse()) restore();
		clock.restore();
		clearContextHandlerSession(sessionId);
		closeQuietly(db);
		__setPiHarnessKindForTesting(undefined);
	}
}

for (const kind of ["omp", "pi"] as const) {
	for (const seconds of [26, 35, 89]) {
		test(`${kind} serves the managed request after the host froze for ${seconds} s inside appendCompaction`, async () => {
			const pass = await runPass(kind, { hostMs: seconds * 1000 });
			expect(pass.notices).toEqual([]);
			expect(pass.hostErrors).toEqual([]);
			expect(pass.aborted).toBe(false);
			expect(pass.text).toContain("<session-history>");
			expect(pass.appends).toBe(1);
			// The write that clears the row runs right after the freeze.
			expect(pass.markerWaiting).toBe(false);
		});
	}

	test(`${kind} still refuses a pass whose own work takes 26 s`, async () => {
		const pass = await runPass(kind, { hostMs: 0, ownMsBefore: 26_000 });
		expect(pass.aborted).toBe(true);
		expect(pass.appends).toBe(0);
		expect(pass.notices[0]).toContain("elapsed=26000ms recovery=");
	});

	test(`${kind} charges its own work after a host freeze and names the marker step`, async () => {
		const pass = await runPass(kind, { hostMs: 35_000, ownMsAfter: 26_000 });
		expect(pass.aborted).toBe(true);
		expect(pass.markerWaiting).toBe(true);
		expect(pass.notices[0]).toContain(
			"stage=compaction marker elapsed=61000ms (host compaction 35000ms)",
		);
		expect(pass.notices[0]).not.toContain("historian scheduling");
	});

	test(`${kind} starts no search after a long host call, and settles the prompt without a hint`, async () => {
		const short = await runPass(kind, { hostMs: 1_000, autoSearch: true });
		expect(short.searches).toBe(1);
		expect(short.text).toContain("<ctx-search-hint>");

		const long = await runPass(kind, { hostMs: 35_000, autoSearch: true });
		expect(long.searches).toBe(0);
		expect(long.hostErrors).toEqual([]);
		expect(long.aborted).toBe(false);
		expect(long.text).toContain("<session-history>");
		expect(long.text).not.toContain("<ctx-search-hint>");
		expect(long.decisions).toEqual([
			{ messageId: "entry-3", decision: "no-hint", reason: "timeout" },
		]);
	});

	test(`${kind} keeps a hint it already served when it can't search`, async () => {
		const pass = await runPass(kind, {
			hostMs: 35_000,
			autoSearch: true,
			savedHint: "\n\n<ctx-search-hint>served before</ctx-search-hint>",
		});
		expect(pass.searches).toBe(0);
		expect(pass.text).toContain("served before");
	});

	test(`${kind} adds no hint to a turn already sent without one`, async () => {
		// Another process saved a hint for the prompt this one had sent plain.
		for (const hostMs of [1_000, 35_000]) {
			const pass = await runPass(kind, {
				hostMs,
				autoSearch: true,
				savedHint: "\n\n<ctx-search-hint>from elsewhere</ctx-search-hint>",
				servedWithoutHint: true,
			});
			expect(pass.text).toContain(prompt);
			expect(pass.text).not.toContain("<ctx-search-hint>");
		}
	});
}

test("pi doesn't wait for the summarizer or run the pipeline again after a long host call", async () => {
	const short = await runPass("pi", { hostMs: 1_000, overWindow: true });
	expect(short.historianJoins).toBe(1);
	expect(short.pipelineRuns).toBe(2);
	expect(short.aborted).toBe(true);
	expect(short.notices[0]).toContain("this turn was not sent");

	const long = await runPass("pi", { hostMs: 35_000, overWindow: true });
	expect(long.historianJoins).toBe(0);
	expect(long.pipelineRuns).toBe(1);
	expect(long.appends).toBe(1);
	expect(long.aborted).toBe(true);
	expect(long.notices[0]).toContain("this turn was not sent");
});
