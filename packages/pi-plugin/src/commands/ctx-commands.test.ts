import { afterEach, beforeEach, describe, expect, it, spyOn } from "bun:test";
import { MagicContextConfigSchema } from "@magic-context/core/config/schema/magic-context";
import {
	getCompartments,
	getRecompPartialRange,
	getRecompStaging,
	replaceAllCompartmentState,
} from "@magic-context/core/features/magic-context/compartment-storage";
import { writeTaskScheduleState } from "@magic-context/core/features/magic-context/dreamer/storage-task-schedule";
import { resolveProjectIdentity } from "@magic-context/core/features/magic-context/memory/project-identity";
import { getMemoriesByProject } from "@magic-context/core/features/magic-context/memory/storage-memory";
import { runMigrations } from "@magic-context/core/features/magic-context/migrations";
import {
	getHistorianFailureState,
	getPendingOps,
	getPendingPiCompactionMarkerState,
	insertTag,
} from "@magic-context/core/features/magic-context/storage";
import { initializeDatabase } from "@magic-context/core/features/magic-context/storage-db";
import { queuePendingOp } from "@magic-context/core/features/magic-context/storage-ops";
import {
	clearProducerModelObservations,
	observeProducerModelsForTest,
} from "@magic-context/core/hooks/magic-context/producer-window-test-support";
import * as rawSession from "@magic-context/core/hooks/magic-context/read-session-chunk";
import { Database } from "@magic-context/core/shared/sqlite";
import {
	hostTurn,
	track,
} from "../../../plugin/src/features/magic-context/memory/embedding-worker-observer.fixture";

import {
	consumeDeferredHistoryRefresh,
	consumeDeferredMaterialization,
} from "../context-handler";
import { resolveHistorianFromConfig } from "../index";
import { buildPiHistorianCommandOptions } from "../pi-historian-command-options";
import {
	abortInFlightRecomps,
	awaitInFlightRecomps,
} from "../pi-recomp-runner";
import { registerCtxDreamCommand } from "./ctx-dream";
import { registerCtxFlushCommand } from "./ctx-flush";
import { registerCtxRecompCommand } from "./ctx-recomp";
import { registerCtxRescoreCommand } from "./ctx-rescore";
import { registerCtxStatusCommand } from "./ctx-status";
import { registerCtxWrapupCommand } from "./ctx-wrapup";

type Handler = (args: string, ctx: MockCommandContext) => Promise<void>;

interface AppendedEntry {
	customType: string;
	data: {
		title: string;
		text: string;
		level?: "info" | "success" | "warning" | "error";
		details?: unknown;
	};
}

interface MockCommandContext {
	cwd: string;
	hasUI?: boolean;
	mode?: "rpc";
	ui: {
		custom: (factory: unknown, options?: unknown) => Promise<unknown>;
		notify?: (text: string, type?: string) => void;
		setStatus?: (key: string, text: string) => void;
	};
	model?: {
		provider: string;
		id: string;
		contextWindow?: number;
		maxTokens?: number;
	};
	sessionManager: {
		getSessionId: () => string | undefined;
		getBranch?: () => unknown[];
	};
	getContextUsage: () => {
		contextWindow: number;
		tokens: number;
		percent: number;
	};
}

function createDb() {
	const db = new Database(":memory:");
	initializeDatabase(db);
	runMigrations(db);
	return db;
}

function createMockPi(onAppend?: (count: number) => void) {
	const handlers = new Map<string, Handler>();
	const sent: AppendedEntry[] = [];
	return {
		pi: {
			registerCommand(name: string, options: { handler: Handler }) {
				handlers.set(name, options.handler);
			},
			registerEntryRenderer() {},
			appendEntry(customType: string, data: AppendedEntry["data"]) {
				sent.push({ customType, data });
				onAppend?.(sent.length);
			},
			sendMessage() {
				throw new Error("ctx-status must not use sendMessage");
			},
		},
		handlers,
		sent,
	};
}

it("rescore shares grammar and refuses malformed input before Pi runtime resolution", async () => {
	const { pi, handlers, sent } = createMockPi();
	let resolved = 0;
	const calls: string[] = [];
	registerCtxRescoreCommand(pi as never, () => {
		resolved++;
		return async (_sessionId, raw) => {
			calls.push(raw);
			return "preview";
		};
	});
	const ctx = createCtx();
	const handler = handlers.get("ctx-rescore")!;
	for (const text of [
		"confirm",
		"confirm --project",
		"--force",
		"pause now",
		"undo 1 0",
	])
		await handler(text, ctx);
	expect(resolved).toBe(0);
	expect(calls).toEqual([]);
	expect(sent.length).toBe(5);
	expect(sent.every((entry) => entry.data.text.includes("ctx-rescore"))).toBe(
		true,
	);
	await handler("--project", ctx);
	expect(calls).toEqual(["--project"]);
});

function createCtx(sessionId = "ses-1", messageCount = 12): MockCommandContext {
	const customCalls: Array<{ factory: unknown; options: unknown }> = [];
	const entries = Array.from({ length: messageCount }, (_, index) => ({
		id: `m${index + 1}`,
		type: "message",
		message: {
			role: index % 2 === 0 ? "user" : "assistant",
			content:
				index % 2 === 0
					? `message ${index + 1}`
					: [{ type: "text", text: `message ${index + 1}` }],
		},
	}));
	return {
		cwd: "/tmp/project",
		hasUI: false,
		ui: {
			async custom(factory: unknown, options?: unknown) {
				customCalls.push({ factory, options });
				return undefined;
			},
			setStatus() {},
		},
		model: { provider: "anthropic", id: "claude" },
		sessionManager: { getSessionId: () => sessionId, getBranch: () => entries },
		getContextUsage: () => ({
			contextWindow: 100_000,
			tokens: 1_000,
			percent: 1,
		}),
	};
}

function deferred() {
	let resolve!: () => void;
	const promise = new Promise<void>((done) => {
		resolve = done;
	});
	return { promise, resolve };
}

function validCompartmentForPrompt(prompt: string): string {
	const ordinals = [...prompt.matchAll(/^\[(\d+)\] [UAT]:/gm)].map((match) =>
		Number(match[1]),
	);
	const start = ordinals[0];
	const end = ordinals.at(-1);
	if (start === undefined || end === undefined) {
		throw new Error("expected tagged transcript ordinals in historian prompt");
	}
	return `<compartment start="${start}" end="${end}" title="Test history"><p1>Covered messages ${start}-${end}.</p1></compartment>`;
}

function probeLiveCommandContext(ctx: MockCommandContext): {
	endLifecycle(): void;
	lateAccesses(): number;
} {
	let live = true;
	let cwd = ctx.cwd;
	let model = ctx.model;
	let lateAccessCount = 0;
	const guard = () => {
		if (!live) lateAccessCount += 1;
	};
	Object.defineProperty(ctx, "cwd", {
		configurable: true,
		get: () => {
			guard();
			return cwd;
		},
	});
	Object.defineProperty(ctx, "model", {
		configurable: true,
		get: () => {
			guard();
			return model;
		},
	});
	const custom = ctx.ui.custom;
	ctx.ui.custom = (...args) => {
		guard();
		return custom(...args);
	};
	const notify = ctx.ui.notify;
	ctx.ui.notify = (...args) => {
		guard();
		notify?.(...args);
	};
	const setStatus = ctx.ui.setStatus;
	ctx.ui.setStatus = (...args) => {
		guard();
		setStatus?.(...args);
	};
	return {
		endLifecycle() {
			live = false;
			cwd = "/tmp/reused-session-context";
			model = { provider: "other", id: "replacement" };
		},
		lateAccesses: () => lateAccessCount,
	};
}

describe("Pi Magic Context commands", () => {
	it("registers /ctx-status and opens a UI overlay when UI is available", async () => {
		const db = createDb();
		const tagId = insertTag(db, "ses-1", "msg-1", "message", 1234, 1);
		queuePendingOp(db, "ses-1", tagId, "drop");
		const { pi, handlers, sent } = createMockPi();
		const customCalls: Array<{ factory: unknown; options: unknown }> = [];
		const ctx = {
			...createCtx(),
			hasUI: true,
			ui: {
				async custom(factory: unknown, options?: unknown) {
					customCalls.push({ factory, options });
					return undefined;
				},
			},
		};

		registerCtxStatusCommand(pi as never, {
			db,
			projectIdentity: "/tmp/project",
		});
		await handlers.get("ctx-status")?.("", ctx);

		expect(sent).toHaveLength(0);
		expect(customCalls).toHaveLength(1);
		expect(customCalls[0]?.options).toMatchObject({ overlay: true });
	});

	it("reports an empty Pi model chain loudly in /ctx-status", async () => {
		const db = createDb();
		const { pi, handlers, sent } = createMockPi();
		registerCtxStatusCommand(pi as never, {
			db,
			projectIdentity: "/tmp/project",
			modelChainWarning:
				"Pi model chain empty (no model found): classify-memories, historian",
		});
		await handlers.get("ctx-status")?.("", createCtx());
		expect(sent[0]?.data.text).toContain(
			"WARNING: Pi model chain empty (no model found): classify-memories, historian",
		);
	});

	it("appends a model-invisible status entry without UI", async () => {
		const db = createDb();
		const { pi, handlers, sent } = createMockPi();

		registerCtxStatusCommand(pi as never, {
			db,
			projectIdentity: "/tmp/project",
		});
		await handlers.get("ctx-status")?.("", createCtx());

		expect(sent).toHaveLength(1);
		expect(sent[0]?.customType).toBe("ctx-status");
		expect(sent[0]?.data.text).toContain("Magic Context Status");
		expect(sent[0]?.data.text).not.toContain("##");
	});

	// Was "surfaces the active profile in /ctx-status text and dialog data": the
	// profile line lived in the diagnostics text, which was deleted along with
	// the argument that reached it. The structured dialog data still carries the
	// profile.
	it("surfaces the active profile in /ctx-status dialog data", async () => {
		const db = createDb();
		const { pi, handlers, sent } = createMockPi();
		registerCtxStatusCommand(pi as never, {
			db,
			projectIdentity: "/tmp/project",
			activeProfile: "work",
		});

		await handlers.get("ctx-status")?.("", createCtx());

		expect(sent[0]?.data.details).toMatchObject({ activeProfile: "work" });
	});

	it("refuses an argument now that /ctx-status has one view", async () => {
		const db = createDb();
		const { pi, handlers, sent } = createMockPi();
		registerCtxStatusCommand(pi as never, {
			db,
			projectIdentity: "/tmp/project",
		});

		await handlers.get("ctx-status")?.("diagnostics", createCtx());

		expect(sent[0]?.data.text).toBe("Usage: /ctx-status");
	});

	it("presents /ctx-status through the live RPC command context", async () => {
		const db = createDb();
		const { pi, handlers } = createMockPi();
		const shownA: unknown[] = [];
		const shownB: unknown[] = [];
		const rpcCtx = (sessionId: string, shown: unknown[]) => ({
			...createCtx(sessionId),
			mode: "rpc" as const,
			ui: {
				async custom(factory: unknown) {
					shown.push(factory);
					return undefined;
				},
				notify() {},
			},
		});
		registerCtxStatusCommand(pi as never, {
			db,
			projectIdentity: "/tmp/project",
		});

		await handlers.get("ctx-status")?.("", rpcCtx("ses-a", shownA));
		await handlers.get("ctx-status")?.("", rpcCtx("ses-b", shownB));

		expect(shownA).toHaveLength(1);
		expect(shownB).toHaveLength(1);
	});

	it("/ctx-status keeps the persisted usable limit when command context omits maxTokens", async () => {
		const db = createDb();
		const sessionId = "ses-status-persisted-reserve";
		const inputTokens = 105_932;
		const { persistPiPressureFromMessageEnd } = await import("../index");
		await persistPiPressureFromMessageEnd({
			db,
			sessionId,
			message: {
				role: "assistant",
				usage: {
					input: inputTokens,
					output: 0,
					cacheRead: 0,
					cacheWrite: 0,
					totalTokens: inputTokens,
				},
			},
			piContextWindow: 204_000,
			piModel: {
				provider: "anthropic",
				id: "claude",
				maxTokens: 30_625,
			},
		});
		const { pi, handlers, sent } = createMockPi();
		registerCtxStatusCommand(pi as never, {
			db,
			projectIdentity: "/tmp/project",
		});

		await handlers.get("ctx-status")?.("", {
			...createCtx(sessionId),
			model: {
				provider: "anthropic",
				id: "claude",
				contextWindow: 204_000,
			},
			getContextUsage: () => ({
				tokens: inputTokens,
				percent: (inputTokens / 204_000) * 100,
				contextWindow: 204_000,
			}),
		});

		expect(sent[0]?.data.text).toContain(
			"Context: 61.1% of usable context (105,932 / 173,375 tokens)",
		);
	});

	it("refuses every context-management command in compaction-off mode without mutations", async () => {
		const db = createDb();
		const { pi, handlers, sent } = createMockPi();
		const sessionId = "ses-compaction-off-command";
		const tagId = insertTag(db, sessionId, "message-1", "message", 20, 1);
		queuePendingOp(db, sessionId, tagId, "drop");
		const common = {
			db,
			runner: {} as never,
			historianModel: "test/model",
			historianChunkTokens: 1000,
			memoryEnabled: true,
			autoPromote: false,
			compactionOff: true,
		};
		registerCtxFlushCommand(pi as never, { db, compactionOff: true });
		registerCtxRecompCommand(pi as never, common);
		registerCtxWrapupCommand(pi as never, common);

		for (const name of ["ctx-flush", "ctx-recomp", "ctx-wrapup"]) {
			await handlers.get(name)?.("", createCtx(sessionId));
		}

		expect(sent.map((entry) => entry.data.text)).toEqual([
			"Unavailable: magic-context is in compaction-off mode (compaction.enabled=false).",
			"Unavailable: magic-context is in compaction-off mode (compaction.enabled=false).",
			"Unavailable: magic-context is in compaction-off mode (compaction.enabled=false).",
		]);
		expect(
			db
				.prepare("SELECT COUNT(*) AS n FROM pending_ops WHERE session_id = ?")
				.get(sessionId),
		).toMatchObject({ n: 1 });
	});

	it("registers /ctx-flush and materializes queued pending ops", async () => {
		const db = createDb();
		const tagId = insertTag(db, "ses-1", "msg-1", "message", 1234, 1);
		queuePendingOp(db, "ses-1", tagId, "drop");
		const { pi, handlers, sent } = createMockPi();

		registerCtxFlushCommand(pi as never, { db });
		await handlers.get("ctx-flush")?.("", createCtx());

		expect(sent[0]?.customType).toBe("ctx-status");
		expect(sent[0]?.data.text).toContain("Flushed 1 pending ops");
	});

	it("registers /ctx-dream and starts a run (Dreamer v2 manual path)", async () => {
		const db = createDb();
		const { pi, handlers, sent } = createMockPi();
		const registrationCwds: string[] = [];

		registerCtxDreamCommand(pi as never, {
			db,
			projectDir: "/tmp/project",
			projectIdentity: "/tmp/project",
			registrationOwner: {},
			ensureRegistered: (ctx) => {
				registrationCwds.push(ctx.cwd);
			},
		});
		// Not registered with the dreamer timer in this unit test, so runManual
		// throws "not registered" → the handler reports the failure. We only
		// assert the command is wired and emits a /ctx-dream status message.
		// The injected registration sync runs immediately before runManual.
		await handlers.get("ctx-dream")?.("", createCtx());

		expect(registrationCwds).toEqual(["/tmp/project"]);
		expect(sent[0]?.customType).toBe("ctx-status");
		expect(sent[0]?.data.text).toContain("/ctx-dream");
	});

	it("/ctx-dream returns to an interactive Pi while the run continues", async () => {
		const db = createDb();
		const reported = Promise.withResolvers<void>();
		const { pi, handlers, sent } = createMockPi((count) => {
			if (count === 2) reported.resolve();
		});
		const registration = Promise.withResolvers<void>();
		const entered = Promise.withResolvers<void>();

		registerCtxDreamCommand(pi as never, {
			db,
			projectDir: "/tmp/project",
			projectIdentity: "/tmp/project",
			registrationOwner: {},
			// Stands in for a dream run that takes minutes.
			ensureRegistered: () => {
				entered.resolve();
				return registration.promise;
			},
		});

		// In interactive Pi the command handler is the user's turn: awaiting
		// the run would freeze the REPL until every dream task finished.
		const handled = track(
			Promise.resolve(
				handlers.get("ctx-dream")?.("", { ...createCtx(), hasUI: true }),
			),
		);
		try {
			await Promise.race([entered.promise, handled.promise]);
			await hostTurn();
			expect(handled.settled()).toBe(true);
			expect(sent).toHaveLength(1);
			expect(sent[0]?.data.text).toContain("Starting dream run");
		} finally {
			registration.resolve();
			await handled.promise;
		}

		// The detached run still reports its outcome when it ends (here the
		// project is not registered with the dreamer, so it reports a failure).
		await reported.promise;
		expect(sent).toHaveLength(2);
		expect(sent[1]?.data.title).toBe("/ctx-dream");
	});

	it("/ctx-dream accepts split memory tasks and rejects retired task names", async () => {
		const db = createDb();
		const { pi, handlers, sent } = createMockPi();

		registerCtxDreamCommand(pi as never, {
			db,
			projectDir: "/tmp/project",
			projectIdentity: "/tmp/project",
			registrationOwner: {},
		});

		await handlers.get("ctx-dream")?.("verify", createCtx());
		expect(sent[0]?.data.text).toContain('Running dream task "verify"');

		sent.length = 0;
		await handlers.get("ctx-dream")?.("curate", createCtx());
		expect(sent[0]?.data.text).toContain('Running dream task "curate"');

		for (const retired of [
			"maintain-memory",
			"consolidate",
			"improve",
			"archive-stale",
		]) {
			sent.length = 0;
			await handlers.get("ctx-dream")?.(retired, createCtx());
			expect(sent[0]?.data.text).toContain(`Unknown task "${retired}"`);
		}
	});

	it("/ctx-dream reports friendly disabled state without running", async () => {
		const db = createDb();
		const { pi, handlers, sent } = createMockPi();

		registerCtxDreamCommand(pi as never, {
			db,
			projectDir: "/tmp/project",
			projectIdentity: "/tmp/project",
			registrationOwner: {},
			dreamerEnabled: false,
		});
		await handlers.get("ctx-dream")?.("", createCtx());

		expect(sent[0]?.data.text).toContain("Dreamer is disabled");
	});

	it("/ctx-dream resolves dreamer enablement from the invocation cwd", async () => {
		const db = createDb();
		const { pi, handlers, sent } = createMockPi();

		registerCtxDreamCommand(pi as never, {
			db,
			projectDir: "/tmp/project-a",
			projectIdentity: "/tmp/project-a",
			registrationOwner: {},
			resolveProject: (ctx) => ({
				projectDir: ctx.cwd,
				projectIdentity: ctx.cwd,
			}),
			dreamerEnabled: false,
			resolveDreamerEnabled: (ctx) => ctx.cwd === "/tmp/project-b",
		});

		await handlers.get("ctx-dream")?.("", {
			...createCtx(),
			cwd: "/tmp/project-b",
		});

		expect(sent[0]?.data.text).toContain(
			"Starting dream run for /tmp/project-b",
		);
		expect(sent[0]?.data.text).not.toContain("Dreamer is disabled");
	});

	it("/ctx-status resolves project identity at command time", async () => {
		const db = createDb();
		const { pi, handlers, sent } = createMockPi();
		registerCtxStatusCommand(pi as never, {
			db,
			projectIdentity: "/tmp/boot",
			resolveProject: (ctx) => ({
				projectDir: ctx.cwd,
				projectIdentity: "/tmp/current",
			}),
		});

		await handlers.get("ctx-status")?.("", createCtx());
		expect(sent[0]?.data.details).toMatchObject({
			projectIdentity: "/tmp/current",
		});
	});

	it("/ctx-status passes dreamer enabled field through details", async () => {
		const db = createDb();
		const { pi, handlers, sent } = createMockPi();
		registerCtxStatusCommand(pi as never, {
			db,
			projectIdentity: "/tmp/project",
			dreamer: { runnable: true, scheduleSummary: "verify 0 3 * * *" },
		});

		await handlers.get("ctx-status")?.("", createCtx());
		expect(sent[0]?.data.details).toMatchObject({
			dreamer: {
				enabled: true,
				scheduleSummary: "verify 0 3 * * *",
			},
		});
	});

	it("/ctx-status hides disabled smart-note backlog and past failures", async () => {
		for (const enabled of [true, false]) {
			const db = createDb();
			writeTaskScheduleState(db, {
				projectPath: "/tmp/project",
				task: "evaluate-smart-notes",
				schedule: "0 3 * * *",
				lastRunAt: null,
				nextDueAt: 1,
				lastStatus: "failed",
				lastError: "old evaluation failure",
				retryCount: 2,
			});
			const { pi, handlers, sent } = createMockPi();
			registerCtxStatusCommand(pi as never, {
				db,
				projectIdentity: "/tmp/project",
				smartNotesEnabled: enabled,
				dreamer: { runnable: true },
			});
			await handlers.get("ctx-status")?.("", createCtx());
			expect(JSON.stringify(sent[0]).includes("evaluate-smart-notes")).toBe(
				enabled,
			);
		}
	});

	it("registers /ctx-recomp and requires confirmation before running", async () => {
		const db = createDb();
		const { pi, handlers, sent } = createMockPi();
		let runnerCalled = false;

		registerCtxRecompCommand(pi as never, {
			db,
			runner: {
				run: async () => {
					runnerCalled = true;
					return { ok: true, assistantText: "[]", cost: 0, durationMs: 1 };
				},
			},
			historianModel: "anthropic/claude",
			historianChunkTokens: 32_000,
			memoryEnabled: false,
			autoPromote: false,
		});
		await handlers.get("ctx-recomp")?.("", createCtx());

		expect(runnerCalled).toBe(false);
		expect(sent[0]?.customType).toBe("ctx-status");
		expect(sent[0]?.data.text).toContain("Confirmation Required");
	});

	it("/ctx-recomp resolves historian model from the invocation cwd", async () => {
		const db = createDb();
		const { pi, handlers, sent } = createMockPi();

		registerCtxRecompCommand(pi as never, {
			db,
			runner: {
				run: async () => ({
					ok: true,
					assistantText: "[]",
					cost: 0,
					durationMs: 1,
				}),
			},
			historianModel: undefined,
			historianChunkTokens: 32_000,
			memoryEnabled: false,
			autoPromote: false,
			resolveRuntimeDeps: () => ({
				db,
				runner: {
					run: async () => ({
						ok: true,
						assistantText: "[]",
						cost: 0,
						durationMs: 1,
					}),
				},
				historianModel: "anthropic/claude-from-project-b",
				historianChunkTokens: 32_000,
				memoryEnabled: false,
				autoPromote: false,
			}),
		});

		await handlers.get("ctx-recomp")?.("", {
			...createCtx("ses-recomp-dynamic"),
			cwd: "/tmp/project-b",
		});

		expect(sent[0]?.data.text).toContain("Confirmation Required");
		expect(sent[0]?.data.text).not.toContain("historian.model");
	});

	it("/ctx-recomp --upgrade returns the deprecation hint instead of usage", async () => {
		const db = createDb();
		replaceAllCompartmentState(
			db,
			"ses-upgrade",
			[
				{
					sequence: 1,
					startMessage: 1,
					endMessage: 2,
					startMessageId: "m1",
					endMessageId: "m2",
					title: "legacy",
					content: "legacy content",
				},
			],
			[],
		);
		const { pi, handlers, sent } = createMockPi();

		registerCtxRecompCommand(pi as never, {
			db,
			runner: {
				run: async () => ({
					ok: true,
					assistantText: "[]",
					cost: 0,
					durationMs: 1,
				}),
			},
			historianModel: undefined,
			historianChunkTokens: 32_000,
			memoryEnabled: false,
			autoPromote: false,
		});

		await handlers.get("ctx-recomp")?.("--upgrade", createCtx("ses-upgrade"));

		expect(sent[0]?.data.text).toContain("Magic Recomp Upgrade");
		expect(sent[0]?.data.text).toContain(
			"The `--upgrade` flag is deprecated. Run `/ctx-recomp` to rebuild them in the current format.",
		);
		expect(sent[0]?.data.text).not.toContain("Invalid Arguments");
	});

	it("passes configured historian chunk budget into /ctx-recomp execution", async () => {
		const db = createDb();
		replaceAllCompartmentState(
			db,
			"ses-budget",
			[
				{
					sequence: 1,
					startMessage: 1,
					endMessage: 2,
					startMessageId: "m1",
					endMessageId: "m2",
					title: "old",
					content: "old",
				},
			],
			[],
		);
		const { pi, handlers } = createMockPi();
		let promptText = "";

		registerCtxRecompCommand(pi as never, {
			db,
			runner: {
				run: async (args) => {
					promptText = args.userMessage;
					return { ok: true, assistantText: "[]", cost: 0, durationMs: 1 };
				},
			},
			historianModel: "anthropic/claude",
			historianChunkTokens: 20,
			memoryEnabled: false,
			autoPromote: false,
		});

		const ctx = createCtx("ses-budget");
		const branch = ctx.sessionManager.getBranch?.() as Array<{
			message: { content: unknown };
		}>;
		const firstMessage = branch[0];
		if (!firstMessage) throw new Error("expected a first message fixture");
		firstMessage.message.content = `message 1 ${"word ".repeat(100)}`;
		ctx.sessionManager.getBranch = () => branch;
		// First call shows the confirmation warning; second call confirms and
		// spawns the DETACHED recomp. The recomp now runs in the background
		// (parity with OpenCode), so await the in-flight run before asserting
		// what prompt the historian actually received.
		await handlers.get("ctx-recomp")?.("", ctx);
		await handlers.get("ctx-recomp")?.("", ctx);
		await awaitInFlightRecomps();

		expect(promptText).toContain("[1] U: message 1");
		expect(promptText).not.toContain("[2] A: message 2");
	});

	it("passes boot, live-resolved, and unset output caps through /ctx-recomp", async () => {
		const scenarios: Array<{
			name: string;
			bootCap?: number;
			liveCap?: number;
			live: boolean;
			expected?: number;
		}> = [
			{ name: "boot cap", bootCap: 65_536, live: false, expected: 65_536 },
			{
				name: "live update",
				bootCap: 4096,
				liveCap: 65_536,
				expected: 65_536,
				live: true,
			},
			{
				name: "unset boot cap",
				bootCap: undefined,
				expected: undefined,
				live: false,
			},
			{
				name: "live removal",
				bootCap: 4096,
				liveCap: undefined,
				expected: undefined,
				live: true,
			},
		];
		for (const harness of ["pi", "omp"] as const) {
			for (const [index, scenario] of scenarios.entries()) {
				const db = createDb();
				const sessionId = `ses-recomp-output-cap-${harness}-${index}`;
				const configFor = (maxTokens?: number) =>
					MagicContextConfigSchema.parse({
						historian: {
							...(maxTokens === undefined ? {} : { maxTokens }),
							[harness]: { model: `test/${harness}-historian` },
						},
					});
				const bootConfig = configFor(scenario.bootCap);
				const bootOptions = buildPiHistorianCommandOptions(
					resolveHistorianFromConfig(bootConfig, harness),
					bootConfig,
				);
				const liveOptions = scenario.live
					? buildPiHistorianCommandOptions(
							resolveHistorianFromConfig(configFor(scenario.liveCap), harness),
							configFor(scenario.liveCap),
						)
					: undefined;
				const seenCaps: Array<number | undefined> = [];
				const runner = {
					run: async (options: {
						userMessage: string;
						maxOutputTokens?: number;
					}) => {
						seenCaps.push(options.maxOutputTokens);
						return {
							ok: true as const,
							assistantText: validCompartmentForPrompt(options.userMessage),
							cost: 0,
							durationMs: 1,
						};
					},
				};
				const baseDeps = {
					db,
					runner: runner as never,
					...bootOptions,
					memoryEnabled: false,
					autoPromote: false,
				};
				try {
					const { pi, handlers } = createMockPi();
					registerCtxRecompCommand(pi as never, {
						...baseDeps,
						...(liveOptions
							? {
									resolveRuntimeDeps: () => ({
										...baseDeps,
										...liveOptions,
									}),
								}
							: {}),
					});
					const ctx = createCtx(sessionId);
					await handlers.get("ctx-recomp")?.("", ctx);
					await handlers.get("ctx-recomp")?.("", ctx);
					await awaitInFlightRecomps();

					expect(
						seenCaps.length,
						`${harness} ${scenario.name}`,
					).toBeGreaterThan(0);
					expect(
						seenCaps.every((cap) => cap === scenario.expected),
						`${harness} ${scenario.name}`,
					).toBe(true);
				} finally {
					db.close();
				}
			}
		}
	});

	it("control: a valid /ctx-recomp publishes and stages deferred effects", async () => {
		const sessionId = "ses-recomp-control";
		const db = createDb();
		const { pi, handlers, sent } = createMockPi();
		registerCtxRecompCommand(pi as never, {
			db,
			runner: {
				run: async (args) => ({
					ok: true as const,
					assistantText: validCompartmentForPrompt(args.userMessage),
					cost: 0,
					durationMs: 1,
				}),
			},
			historianModel: "anthropic/claude",
			historianChunkTokens: 100_000,
			memoryEnabled: false,
			autoPromote: false,
		});

		const ctx = createCtx(sessionId);
		await handlers.get("ctx-recomp")?.("", ctx);
		await handlers.get("ctx-recomp")?.("", ctx);
		await awaitInFlightRecomps(sessionId);

		expect(getPendingPiCompactionMarkerState(db, sessionId)).not.toBeNull();
		expect(consumeDeferredHistoryRefresh(sessionId)).toBe(true);
		expect(consumeDeferredMaterialization(sessionId)).toBe(true);
		expect(
			sent.some((entry) => entry.data.text.includes("Magic Recomp — Complete")),
		).toBe(true);
	});

	it("keeps nested tool arguments frozen in the /ctx-recomp prompt", async () => {
		const sessionId = "ses-recomp-frozen-tool-arguments";
		const db = createDb();
		const ctx = createCtx(sessionId, 20);
		const original = "Ship it?";
		const edited = "Rollback instead?";
		const question = { question: original };
		ctx.sessionManager.getBranch?.().splice(
			3,
			1,
			{
				id: "m4",
				type: "message",
				message: {
					role: "assistant",
					content: [
						{
							type: "toolCall",
							id: "call-1",
							name: "question",
							arguments: { questions: [question] },
						},
					],
				},
			},
			{
				id: "tool-result",
				type: "message",
				message: {
					role: "toolResult",
					toolCallId: "call-1",
					toolName: "question",
					content: [{ type: "text", text: "Yes" }],
				},
			},
		);
		// The active status is rendered after the snapshot, before detached work starts.
		ctx.ui.setStatus = (_key, text) => {
			if (text?.endsWith(" · recomp")) question.question = edited;
		};
		const { pi, handlers } = createMockPi();
		let modelInput:
			| { preview: string | undefined; liveQuestion: string }
			| undefined;
		try {
			registerCtxRecompCommand(pi as never, {
				db,
				runner: {
					run: async ({ userMessage }) => {
						modelInput = {
							preview: userMessage
								.split("\n")
								.find((line) => line.includes("TC: Asked user:")),
							liveQuestion: question.question,
						};
						return {
							ok: true,
							assistantText: validCompartmentForPrompt(userMessage),
							durationMs: 1,
						};
					},
				},
				historianModel: "anthropic/claude",
				historianChunkTokens: 100_000,
				memoryEnabled: false,
				autoPromote: false,
			});
			await handlers.get("ctx-recomp")?.("", ctx);
			await handlers.get("ctx-recomp")?.("", ctx);
			await awaitInFlightRecomps(sessionId);

			expect(modelInput?.liveQuestion).toBe(edited);
			expect(modelInput?.preview).toContain(
				`TC: Asked user: ${original} → Yes`,
			);
			expect(modelInput?.preview).not.toContain(edited);
		} finally {
			consumeDeferredHistoryRefresh(sessionId);
			consumeDeferredMaterialization(sessionId);
			db.close();
		}
	});

	for (const range of ["", "3-6"]) {
		const path = range ? "range" : "full";
		it.each([
			["unchanged input", null, "", true, undefined],
			["same-length edit in new history", 4, "message X", false, undefined],
			[
				"edit to the first message of the summary",
				"start",
				"Changed first message",
				false,
				undefined,
			],
			[
				"edit to the last message of the summary",
				"end",
				"Changed last message",
				false,
				undefined,
			],
			[
				"same text at the same ordinal with a different id",
				4,
				null,
				false,
				undefined,
			],
			[
				"different-length edit in new history",
				4,
				"a longer edited message",
				false,
				undefined,
			],
			[
				"edit outside new history",
				range ? 2 : 20,
				"edited outside new history",
				true,
				undefined,
			],
			["released split question rendering", null, "", true, "question"],
			[
				"rewritten rendered question result",
				null,
				"different answer",
				false,
				"question",
			],
			[
				"rewrite of unrendered tool output, thinking and image",
				null,
				"rewritten output",
				true,
				"read",
			],
		] as const)(`${path} recomp handles %s`, async (_case, ordinal, replacement, publishes, tool) => {
			const db = createDb();
			const sessionId = `ses-recomp-input-${path}`;
			const ctx = createCtx(sessionId, 20);
			const branch = ctx.sessionManager.getBranch?.() as Array<{
				id: string;
				type: string;
				message: {
					content: unknown;
					role: string;
					toolCallId?: string;
					toolName?: string;
				};
			}>;
			const toolResult = {
				role: "toolResult",
				toolCallId: "call-1",
				toolName: tool,
				content: [{ type: "text", text: "YES_FROM_RESULT" }],
			};
			const thinking = { type: "thinking", thinking: "initial reasoning" };
			const image = {
				type: "image",
				mimeType: "image/png",
				data: "initial image",
			};
			if (tool) {
				branch[3].message.content = [
					{ type: "text", text: "message 4" },
					thinking,
					{
						type: "toolCall",
						id: "call-1",
						name: tool,
						arguments: {
							questions: [{ question: "Ship it?" }],
							path: "test.txt",
						},
					},
				];
				branch[4].message.content = [
					{ type: "text", text: "message 5" },
					image,
				];
				branch.splice(4, 0, {
					id: "tool-result",
					type: "message",
					message: toolResult,
				});
			}
			const { pi, handlers, sent } = createMockPi();
			try {
				replaceAllCompartmentState(
					db,
					sessionId,
					[1, 3, 5].map((start, sequence) => ({
						sequence,
						startMessage: start,
						endMessage: start + 1,
						startMessageId: `m${start}`,
						endMessageId: `m${start + 1}`,
						title: `Original ${start}`,
						content: `Original history ${start}`,
					})),
					[],
				);
				insertTag(db, sessionId, "m4:p0", "message", 9, 1);
				const readPublished = () => ({
					compartments: getCompartments(db, sessionId),
					memories: getMemoriesByProject(db, resolveProjectIdentity(ctx.cwd)),
					drops: getPendingOps(db, sessionId),
					marker: getPendingPiCompactionMarkerState(db, sessionId),
				});
				const before = readPublished();
				let modelCalls = 0;
				let prompt = "";
				let undoEdit: (() => void) | undefined;
				registerCtxRecompCommand(pi as never, {
					db,
					runner: {
						run: async (args) => {
							modelCalls++;
							prompt = args.userMessage;
							const assistantText = validCompartmentForPrompt(prompt);
							if (tool && replacement) {
								toolResult.content = [{ type: "text", text: replacement }];
								thinking.thinking = "cleared";
								image.data = "new image";
							}
							if (ordinal !== null) {
								const editedOrdinal =
									typeof ordinal === "number"
										? ordinal
										: Number(
												assistantText.match(
													new RegExp(`${ordinal}="(\\d+)"`),
												)?.[1],
											);
								const entry = branch[editedOrdinal - 1];
								const {
									id,
									message: { content },
								} = entry;
								undoEdit = () => {
									entry.id = id;
									entry.message.content = content;
								};
								if (replacement === null) entry.id = "replacement-id";
								else
									entry.message.content = [{ type: "text", text: replacement }];
							}
							return {
								ok: true,
								assistantText,
								durationMs: 1,
							};
						},
					},
					historianModel: "anthropic/claude",
					historianChunkTokens: 100_000,
					memoryEnabled: true,
					autoPromote: true,
				});
				const attempts = publishes ? 1 : 3;
				for (let attempt = 1; attempt <= attempts; attempt++) {
					toolResult.content = [{ type: "text", text: "YES_FROM_RESULT" }];
					undoEdit?.();
					await handlers.get("ctx-recomp")?.(range, ctx);
					await handlers.get("ctx-recomp")?.(range, ctx);
					await awaitInFlightRecomps(sessionId);
					expect(modelCalls).toBe(attempt);
					if (tool === "question")
						expect(prompt).toContain(
							"TC: Asked user: Ship it? → YES_FROM_RESULT",
						);
					if (tool === "read") expect(prompt).not.toContain("YES_FROM_RESULT");
					if (publishes) {
						expect(
							readPublished().compartments.some(
								(row) => row.title === "Test history",
							),
						).toBe(true);
						expect(consumeDeferredHistoryRefresh(sessionId)).toBe(true);
						expect(consumeDeferredMaterialization(sessionId)).toBe(true);
					} else {
						expect(readPublished()).toEqual(before);
						expect(consumeDeferredHistoryRefresh(sessionId)).toBe(false);
						expect(consumeDeferredMaterialization(sessionId)).toBe(false);
						expect(sent.at(-1)?.data.text).toContain(
							attempt === 3
								? "Magic Recomp — Failed"
								: "Magic Recomp — Deferred",
						);
						expect(getHistorianFailureState(db, sessionId).failureCount).toBe(
							attempt === 3 ? 1 : 0,
						);
					}
				}
			} finally {
				consumeDeferredHistoryRefresh(sessionId);
				consumeDeferredMaterialization(sessionId);
				db.close();
			}
		});
	}

	it.each([
		false,
		true,
	])("rechecks rewritten staging after a failed range promote (edited: %s)", async (edit) => {
		const db = createDb();
		const sessionId = `ses-recomp-rewritten-staging-${edit}`;
		const ctx = createCtx(sessionId, 20);
		const entries = ctx.sessionManager.getBranch?.() as Array<{
			message: { content: unknown };
		}>;
		const { pi, handlers, sent } = createMockPi();
		let modelCalls = 0;
		try {
			replaceAllCompartmentState(
				db,
				sessionId,
				[
					{
						sequence: 0,
						startMessage: 1,
						endMessage: 6,
						startMessageId: "m1",
						endMessageId: "m6",
						title: "Original",
						content: "Original history",
					},
				],
				[],
			);
			const before = getCompartments(db, sessionId);
			registerCtxRecompCommand(pi as never, {
				db,
				runner: {
					run: async ({ userMessage }) => {
						modelCalls++;
						return {
							ok: true,
							assistantText: validCompartmentForPrompt(userMessage),
							durationMs: 1,
						};
					},
				},
				historianModel: "anthropic/claude",
				historianChunkTokens: 100_000,
			});
			db.exec(`CREATE TEMP TRIGGER fail_promote BEFORE INSERT ON compartments
				BEGIN SELECT RAISE(ABORT, 'force promote failure'); END`);
			const rebuild = async () => {
				await handlers.get("ctx-recomp")?.("1-6", ctx);
				await handlers.get("ctx-recomp")?.("1-6", ctx);
				await awaitInFlightRecomps(sessionId);
			};
			await rebuild();
			expect(sent.at(-1)?.data.text).toContain("Magic Recomp — Failed");
			expect(getCompartments(db, sessionId)).toEqual(before);
			expect(getRecompStaging(db, sessionId)?.passCount).toBe(2);
			expect(modelCalls).toBe(1);
			db.exec("DROP TRIGGER fail_promote");
			if (edit)
				entries[3].message.content = [
					{ type: "text", text: "Edited while staged" },
				];
			await rebuild();
			expect(modelCalls).toBe(1);
			expect(getRecompStaging(db, sessionId)).toBeNull();
			if (edit) {
				expect(sent.at(-1)?.data.text).toContain("Magic Recomp — Deferred");
				expect(getCompartments(db, sessionId)).toEqual(before);
			} else {
				expect(sent.at(-1)?.data.text).toContain(
					"Magic Recomp — Partial Complete",
				);
				expect(getCompartments(db, sessionId).map((row) => row.title)).toEqual([
					"Test history",
				]);
			}
		} finally {
			consumeDeferredHistoryRefresh(sessionId);
			consumeDeferredMaterialization(sessionId);
			db.close();
		}
	});

	it.each([
		{ name: "full", changed: 7, kept: 6, starts: [1, 3, 5, 7, 9, 11] },
		{
			name: "full with lookahead",
			changed: 7,
			kept: 4,
			readLength: 3,
			starts: [1, 3, 5, 7, 9, 11],
		},
		{ name: "first pass", changed: 1, kept: 0, starts: [1, 3, 5, 7, 9, 11] },
		{
			name: "shifted position",
			removed: 6,
			kept: 4,
			starts: [1, 3, 5, 7, 9, 11],
		},
		{
			name: "shifted position in lookahead",
			removed: 5,
			kept: 2,
			readLength: 3,
			starts: [1, 3, 5, 7, 9, 11],
		},
		{
			name: "range",
			args: "3-12",
			changed: 9,
			kept: 7,
			starts: [3, 5, 7, 9, 11],
		},
		{
			name: "range with lookahead",
			args: "3-12",
			changed: 9,
			kept: 5,
			readLength: 3,
			starts: [3, 5, 7, 9, 11],
		},
		{ name: "stopped", stopAt: 9, changed: 5, kept: 4, starts: [1, 3, 5, 7] },
		{
			name: "stopped with lookahead",
			stopAt: 9,
			changed: 5,
			kept: 2,
			readLength: 3,
			starts: [1, 3, 5, 7],
		},
	])("cuts and resumes at the verified pass boundary through /ctx-recomp ($name)", async (scenario) => {
		const db = createDb();
		const sessionId = `ses-recomp-prefix-${scenario.name.replaceAll(" ", "-")}`;
		const ctx = createCtx(sessionId, 22);
		const entries = ctx.sessionManager.getBranch?.() as Array<{
			message: { content: unknown };
		}>;
		const padding = " payload".repeat(240);
		for (const [index, entry] of entries.entries()) {
			const text = `message ${index + 1}${padding}`;
			entry.message.content = index % 2 ? [{ type: "text", text }] : text;
		}
		const { pi, handlers, sent } = createMockPi();
		const readStaging = () =>
			db
				.prepare(
					"SELECT * FROM recomp_compartments WHERE session_id = ? ORDER BY sequence",
				)
				.all(sessionId);
		const starts: number[] = [];
		let beforeCheck: unknown[] = [];
		let changeOnCheck = false;
		let resumed = false;
		ctx.sessionManager.getBranch = () => {
			if (changeOnCheck) {
				beforeCheck = readStaging();
				changeOnCheck = false;
				if (scenario.removed) entries.splice(scenario.removed - 1, 1);
				if (scenario.changed)
					entries[scenario.changed - 1].message.content =
						`Edited input${padding}`;
			}
			return entries;
		};
		try {
			if (scenario.args) {
				replaceAllCompartmentState(
					db,
					sessionId,
					[
						[1, 2],
						[3, 12],
						[13, 14],
					].map(([start, end], sequence) => ({
						sequence,
						startMessage: start,
						endMessage: end,
						startMessageId: `m${start}`,
						endMessageId: `m${end}`,
						title: "Original",
						content: "Published before the rebuild",
					})),
					[],
				);
			}
			const original = getCompartments(db, sessionId);
			registerCtxRecompCommand(pi as never, {
				db,
				runner: {
					run: async ({ userMessage }) => {
						const match = userMessage.match(/Messages (\d+)-(\d+):/);
						if (!match)
							throw new Error("historian did not receive a raw range");
						const start = Number(match[1]);
						const end = Math.min(Number(match[2]), start + 1);
						starts.push(start);
						if (!resumed && (end === 12 || start === scenario.stopAt))
							changeOnCheck = true;
						return {
							ok: true,
							assistantText:
								!resumed && start === scenario.stopAt
									? "Invalid history response"
									: `<output>${Array.from(
											{ length: end - start + 1 },
											(_, i) => {
												const n = start + i;
												return `<compartment start="${n}" end="${n}" title="Summary ${n}"><p1>Covered ${n}; prompt ${userMessage.includes("Edited input") ? "saw" : "did not see"} the edit.</p1></compartment>`;
											},
										).join(
											"",
										)}<unprocessed_from>${end + 1}</unprocessed_from></output>`,
							durationMs: 1,
						};
					},
				},
				historianModel: "anthropic/claude",
				historianChunkTokens: (scenario.readLength ?? 2) * 240 + 80,
			});
			const run = async () => {
				const args = scenario.args ?? "";
				await handlers.get("ctx-recomp")?.(args, ctx);
				await handlers.get("ctx-recomp")?.(args, ctx);
				await awaitInFlightRecomps(sessionId);
			};
			await run();
			expect([...new Set(starts)]).toEqual(
				scenario.stopAt
					? [...scenario.starts, scenario.stopAt]
					: scenario.starts,
			);
			expect(sent.at(-1)?.data.text).toStartWith("## Magic Recomp — Deferred");
			expect(getCompartments(db, sessionId)).toEqual(original);
			expect(beforeCheck).toHaveLength(
				scenario.stopAt ? 8 : scenario.args ? 11 : 12,
			);
			expect(readStaging()).toEqual(beforeCheck.slice(0, scenario.kept));
			if (!scenario.kept) {
				expect(sent.at(-1)?.data.text).toBe(
					"## Magic Recomp — Deferred\n\nRaw history changed while the historian was running. Your current history is unchanged. Run /ctx-recomp again to read the current messages.",
				);
				return;
			}
			expect(sent.at(-1)?.data.text).toContain(
				`Kept ${scenario.kept - (scenario.args ? 1 : 0)} rebuilt summaries`,
			);
			if (scenario.args)
				expect(getRecompPartialRange(db, sessionId)).toEqual({
					start: 3,
					end: 12,
				});
			starts.length = 0;
			resumed = true;
			await run();
			expect(starts).toEqual(
				[1, 3, 5, 7, 9, 11].filter((start) => start > scenario.kept),
			);
			expect(sent.at(-1)?.data.text).toContain(
				scenario.args ? "Partial Complete" : "— Complete",
			);
			expect(readStaging()).toEqual([]);
		} finally {
			consumeDeferredHistoryRefresh(sessionId);
			consumeDeferredMaterialization(sessionId);
			db.close();
		}
	});

	it("reads the Pi snapshot outside the stopped publication write lock", async () => {
		const db = createDb();
		const sessionId = "ses-pi-stopped-publication-lock";
		const ctx = createCtx(sessionId, 22);
		const { pi, handlers, sent } = createMockPi();
		const ordinalReads: { id: string; locked: boolean }[] = [];
		let stopping = false;
		let committed = false;
		const register = rawSession.setRawMessageProvider;
		const providerSpy = spyOn(
			rawSession,
			"setRawMessageProvider",
		).mockImplementation((id, provider) =>
			id !== sessionId
				? register(id, provider)
				: register(id, {
						...provider,
						readMessageOrdinalById: (messageId) => {
							if (stopping && !committed)
								ordinalReads.push({ id: messageId, locked: db.inTransaction });
							return (
								provider
									.readMessages()
									.find((message) => message.id === messageId)?.ordinal ?? null
							);
						},
					}),
		);
		try {
			replaceAllCompartmentState(
				db,
				sessionId,
				[
					{
						sequence: 0,
						startMessage: 1,
						endMessage: 2,
						startMessageId: "m1",
						endMessageId: "m2",
						title: "Original",
						content: "Published before the rebuild",
					},
				],
				[],
			);
			const exec = db.exec.bind(db);
			const transactions: string[] = [];
			spyOn(db, "exec").mockImplementation((sql) => {
				if (stopping && !committed) {
					transactions.push(sql);
					if (sql === "COMMIT") committed = true;
				}
				return exec(sql);
			});
			registerCtxRecompCommand(pi as never, {
				db,
				runner: {
					run: async ({ userMessage }) => {
						const first = userMessage.includes("Messages 1-");
						if (!first) stopping = true;
						return {
							ok: true,
							assistantText: first
								? '<output><compartment start="1" end="2" title="Rebuilt"><p1>Covered messages 1 and 2.</p1></compartment><unprocessed_from>3</unprocessed_from></output>'
								: "Invalid history response",
							durationMs: 1,
						};
					},
				},
				historianModel: "anthropic/claude",
				historianChunkTokens: 10_000,
			});
			await handlers.get("ctx-recomp")?.("", ctx);
			await handlers.get("ctx-recomp")?.("", ctx);
			await awaitInFlightRecomps(sessionId);
			expect(sent.at(-1)?.data.text).toContain("Magic Recomp — Partial");
			expect(getCompartments(db, sessionId).map((row) => row.title)).toEqual([
				"Rebuilt",
			]);
			// Clearing the render cache nests under the one publication writer.
			expect(transactions).toEqual([
				"BEGIN IMMEDIATE",
				"SAVEPOINT mc_tx_sp",
				"RELEASE mc_tx_sp",
				"COMMIT",
			]);
			expect(ordinalReads).toEqual([
				{ id: "m2", locked: false },
				{ id: "m2", locked: false },
			]);
		} finally {
			providerSpy.mockRestore();
			consumeDeferredHistoryRefresh(sessionId);
			consumeDeferredMaterialization(sessionId);
			db.close();
		}
	});

	it.each([
		"journal and notifications",
		"footer",
	] as const)("keeps detached recomp out of the current session's %s after a switch", async (surface) => {
		const sessionId = `ses-recomp-source-${surface}`;
		const db = createDb();
		const { pi, handlers, sent } = createMockPi();
		const runStarted = deferred();
		const releaseRun = deferred();
		let activeSessionId = sessionId;
		const ctx = createCtx(sessionId);
		const notifications: string[] = [];
		const footer: { sessionId: string; text: string }[] = [];
		ctx.mode = "rpc";
		ctx.ui.notify = (text) => notifications.push(text);
		ctx.ui.setStatus = (_key, text) => {
			footer.push({ sessionId: activeSessionId, text });
		};
		ctx.sessionManager.getSessionId = () => activeSessionId;
		registerCtxRecompCommand(pi as never, {
			db,
			runner: {
				run: async ({ userMessage }) => {
					runStarted.resolve();
					await releaseRun.promise;
					return {
						ok: true,
						assistantText: validCompartmentForPrompt(userMessage),
						durationMs: 1,
						cost: 0,
					};
				},
			},
			historianModel: "anthropic/claude",
			historianChunkTokens: 10_000,
			memoryEnabled: false,
			autoPromote: false,
		});
		try {
			const command = handlers.get("ctx-recomp")!;
			await command("", ctx);
			await command("", ctx);
			await runStarted.promise;
			expect(sent.at(-1)?.data.text).toContain("Recomp started");
			expect(footer.at(-1)?.text).toEndWith(" · recomp");
			sent.length = 0;
			notifications.length = 0;
			footer.length = 0;
			// A fork can share the entire verified prefix with the source.
			// Keep the branch contents and change only the active session id.
			activeSessionId = `${sessionId}-destination`;
			releaseRun.resolve();
			await awaitInFlightRecomps(sessionId);
			expect(getCompartments(db, sessionId)).toHaveLength(1);
			expect(getCompartments(db, activeSessionId)).toEqual([]);
			if (surface === "footer") {
				expect(footer).toEqual([]);
			} else {
				expect(sent).toEqual([]);
				expect(notifications).toEqual([]);
			}
		} finally {
			releaseRun.resolve();
			await awaitInFlightRecomps(sessionId);
			consumeDeferredHistoryRefresh(sessionId);
			consumeDeferredMaterialization(sessionId);
			db.close();
		}
	});

	it("still posts detached recomp status when the current session ID becomes unknown", async () => {
		const sessionId = "ses-recomp-unknown-current";
		const db = createDb();
		const { pi, handlers, sent } = createMockPi();
		const ctx = createCtx(sessionId);
		let activeSessionId: string | undefined = sessionId;
		const notifications: string[] = [];
		ctx.sessionManager.getSessionId = () => activeSessionId;
		ctx.mode = "rpc";
		ctx.ui.notify = (text) => notifications.push(text);
		registerCtxRecompCommand(pi as never, {
			db,
			runner: {
				run: async ({ userMessage }) => {
					activeSessionId = undefined;
					return {
						ok: true,
						assistantText: validCompartmentForPrompt(userMessage),
						durationMs: 1,
						cost: 0,
					};
				},
			},
			historianModel: "anthropic/claude",
			historianChunkTokens: 10_000,
			memoryEnabled: false,
			autoPromote: false,
		});
		try {
			const command = handlers.get("ctx-recomp")!;
			await command("", ctx);
			await command("", ctx);
			await awaitInFlightRecomps(sessionId);
			expect(getCompartments(db, sessionId)).toHaveLength(1);
			expect(sent.at(-1)?.customType).toBe("ctx-status");
			const text = sent.at(-1)?.data.text;
			expect(text).toContain("Magic Recomp — Complete");
			expect(notifications.at(-1)).toBe(text);
		} finally {
			await awaitInFlightRecomps(sessionId);
			consumeDeferredHistoryRefresh(sessionId);
			consumeDeferredMaterialization(sessionId);
			db.close();
		}
	});

	it("fences /ctx-recomp side effects when an aborted runner settles late", async () => {
		const sessionId = "ses-recomp-late";
		const db = createDb();
		const { pi, handlers, sent } = createMockPi();
		const runStarted = deferred();
		const releaseRun = deferred();
		let observedSignal: AbortSignal | undefined;
		let observedDirectory: string | undefined;
		registerCtxRecompCommand(pi as never, {
			db,
			runner: {
				run: async (args) => {
					observedSignal = args.signal;
					observedDirectory = args.cwd;
					runStarted.resolve();
					await releaseRun.promise;
					return {
						ok: true as const,
						assistantText: validCompartmentForPrompt(args.userMessage),
						cost: 0,
						durationMs: 1,
					};
				},
			},
			historianModel: "anthropic/claude",
			historianChunkTokens: 20,
			memoryEnabled: false,
			autoPromote: false,
		});

		const ctx = createCtx(sessionId);
		const contextProbe = probeLiveCommandContext(ctx);
		let branchReads = 0;
		const getBranch = ctx.sessionManager.getBranch;
		ctx.sessionManager.getBranch = () => {
			branchReads += 1;
			if (branchReads > 1) throw new Error("late session access");
			return getBranch?.() ?? [];
		};
		await handlers.get("ctx-recomp")?.("", ctx);
		await handlers.get("ctx-recomp")?.("", ctx);
		await runStarted.promise;
		const sentBeforeAbort = sent.length;

		abortInFlightRecomps(sessionId);
		contextProbe.endLifecycle();
		releaseRun.resolve();
		await awaitInFlightRecomps(sessionId);

		expect(observedSignal?.aborted).toBe(true);
		expect(observedDirectory).toBe("/tmp/project");
		expect(contextProbe.lateAccesses()).toBe(0);
		expect(branchReads).toBe(1);
		expect(sent).toHaveLength(sentBeforeAbort);
		expect(getPendingPiCompactionMarkerState(db, sessionId)).toBeNull();
		expect(consumeDeferredHistoryRefresh(sessionId)).toBe(false);
		expect(consumeDeferredMaterialization(sessionId)).toBe(false);
	});
});

beforeEach(async () => {
	await observeProducerModelsForTest([
		"test/model",
		"anthropic/claude",
		"anthropic/claude-from-project-b",
	]);
});
afterEach(clearProducerModelObservations);
