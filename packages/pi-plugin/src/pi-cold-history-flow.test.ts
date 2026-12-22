import { afterEach, expect, spyOn, test } from "bun:test";
import { mkdirSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { SessionManager } from "@earendil-works/pi-coding-agent";
import {
	appendCompartments,
	getLastCompartmentEndMessageId,
} from "@magic-context/core/features/magic-context/compartment-storage";
import * as identityModule from "@magic-context/core/features/magic-context/memory/project-identity";
import * as messageIndexModule from "@magic-context/core/features/magic-context/message-index-async";
import {
	getPendingPiCompactionMarkerState,
	updateSessionMeta,
} from "@magic-context/core/features/magic-context/storage";
import { closeQuietly } from "@magic-context/core/shared/sqlite-helpers";
import {
	awaitInFlightHistorians,
	clearContextHandlerSession,
	registerPiContextHandler,
} from "./context-handler";
import { __setPiHarnessKindForTesting } from "./pi-harness-kind";
import type { SubagentRunner } from "./subagent-runner";
import { assistantMessage, createTestDb, userMessage } from "./test-utils.test";

const cleanups: (() => void)[] = [];
afterEach(() => {
	for (const cleanup of cleanups.splice(0).reverse()) cleanup();
});

const WINDOW = 200_000;

/** Text the tokenizer can't compress, so a few turns are worth a summary. */
function denseText(seed: number): string {
	let state = seed;
	return Array.from({ length: 1_800 }, () => {
		state = (Math.imul(state, 1_103_515_245) + 12_345) >>> 0;
		return state.toString(36);
	}).join(" ");
}

// Oh My Pi moves the bodies of messages before the newest compaction to disk,
// loads one for good when it is read, and serializes the loaded ones again at
// the next compaction. Everything between two markers is covered here: passes,
// the summarizer's trigger, input, validation and publication, and the marker.
test("a published summary and its marker read no message body from before the last marker", async () => {
	// Under NODE_ENV=test the summarizer's trigger reads the whole branch to
	// build its boundary; this test needs the boundary code that ships.
	const nodeEnv = process.env.NODE_ENV;
	process.env.NODE_ENV = "production";
	cleanups.push(() => {
		process.env.NODE_ENV = nodeEnv;
	});
	__setPiHarnessKindForTesting("pi");
	cleanups.push(() => __setPiHarnessKindForTesting(undefined));
	const dir = join(tmpdir(), `mc-pi-cold-flow-${crypto.randomUUID()}`);
	mkdirSync(dir, { recursive: true });
	cleanups.push(() => rmSync(dir, { recursive: true, force: true }));
	const identity = spyOn(
		identityModule,
		"resolveProjectIdentityForSession",
	).mockReturnValue("git:cold-flow");
	cleanups.push(() => identity.mockRestore());
	// The search index reads each message once, when it is new to the index.
	const index = spyOn(
		messageIndexModule,
		"scheduleReconciliation",
	).mockImplementation(() => {});
	cleanups.push(() => index.mockRestore());
	const db = createTestDb();
	cleanups.push(() => closeQuietly(db));
	const sessionId = "cold-flow";
	const manager = SessionManager.create(process.cwd(), dir, { id: sessionId });
	cleanups.push(() => clearContextHandlerSession(sessionId));

	let clock = Date.UTC(2026, 0, 1);
	const add = (message: unknown) => manager.appendMessage(message as never);
	const ids: string[] = [];
	for (let index = 0; index < 60; index++) {
		clock += 1_000;
		ids.push(
			add(
				index % 2
					? assistantMessage(`old reply ${index}`, clock)
					: userMessage(`old prompt ${index}`, clock),
			),
		);
	}
	appendCompartments(db, sessionId, [
		{
			sequence: 0,
			startMessage: 1,
			endMessage: 50,
			startMessageId: ids[0] as string,
			endMessageId: ids[49] as string,
			title: "Earlier",
			content: "Earlier work.",
		},
	]);
	updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });

	const reads = new Set<string>();
	const moveOldBodiesToDisk = () => {
		const branch = manager.getBranch();
		const marker = branch.findLast((entry) => entry.type === "compaction");
		if (marker?.type !== "compaction") throw new Error("no marker");
		for (const entry of branch) {
			if (entry.id === marker.firstKeptEntryId) break;
			if (entry.type !== "message") continue;
			const message = entry.message as { content?: unknown; role: string };
			const { content } = message;
			Object.defineProperty(message, "content", {
				enumerable: true,
				configurable: true,
				get: () => {
					reads.add(entry.id);
					return content;
				},
			});
		}
	};

	let summaries = 0;
	const runner = {
		harness: "pi",
		run: async ({ userMessage }: { userMessage: string }) => {
			const range = /Messages (\d+)-(\d+):/.exec(userMessage);
			if (!range) throw new Error("the summarizer got no messages");
			summaries++;
			return {
				ok: true,
				assistantText: `<compartment start="${range[1]}" end="${range[2]}" title="Part ${summaries}"><p1>Reviewed part ${summaries} of the records and kept the recent turns.</p1></compartment>`,
				durationMs: 1,
			};
		},
	} as unknown as SubagentRunner;
	const handlers = new Map<string, (event: unknown, ctx: unknown) => unknown>();
	registerPiContextHandler(
		{
			on: (name: string, handler: never) => handlers.set(name, handler),
			registerCommand() {},
			sendUserMessage() {},
			sendMessage() {},
			appendEntry() {},
		} as never,
		{
			db,
			protectedTags: 0,
			protectedTokens: 6_000,
			scheduler: { executeThresholdPercentage: 65 },
			injection: { injectionBudgetTokens: 2_000 },
			historian: {
				runner,
				model: "mock/mock",
				historianChunkTokens: 60_000,
				historianContextLimit: 200_000,
				executeThresholdPercentage: 65,
				protectedTags: 0,
			},
		},
	);
	const pass = async (percent: number) => {
		clock += 1_000;
		add(userMessage("continue", clock));
		const tokens = (WINDOW * percent) / 100;
		updateSessionMeta(db, sessionId, {
			lastResponseTime: Date.now(),
			cacheTtl: "59m",
			lastContextPercentage: percent,
			lastInputTokens: tokens,
		});
		await handlers.get("context")?.(
			{ messages: structuredClone(manager.buildSessionContext().messages) },
			{
				cwd: process.cwd(),
				hasUI: false,
				isIdle: () => false,
				signal: new AbortController().signal,
				ui: { notify() {} },
				model: {
					provider: "anthropic",
					id: "claude-sonnet-4-5",
					contextWindow: WINDOW,
				},
				sessionManager: manager,
				getContextUsage: () => ({
					tokens,
					percent,
					contextWindow: WINDOW,
				}),
			},
		);
		clock += 1_000;
		add(assistantMessage("continued", clock));
	};
	const until = async (done: () => boolean) => {
		for (let i = 0; i < 400 && !done(); i++) await Bun.sleep(25);
		expect(done()).toBe(true);
	};
	let lastSummarized: string | null = null;
	const markers = () =>
		manager.getBranch().filter((entry) => entry.type === "compaction").length;

	for (let round = 1; round <= 3; round++) {
		// The summarizer has a token quota per time window; a new one starts here.
		db.prepare(
			"UPDATE session_meta SET protected_tail_drain_window_started_at = 0, protected_tail_drain_tokens = 0",
		).run();
		for (let turn = 0; turn < 8; turn++) {
			clock += 1_000;
			add(userMessage(`review ${denseText(round * 100 + turn)}`, clock));
			clock += 1_000;
			add(assistantMessage(`reviewed ${turn}`, clock));
		}
		await pass(40);
		await until(() => summaries === round);
		await awaitInFlightHistorians(sessionId);
		expect(getPendingPiCompactionMarkerState(db, sessionId)).not.toBeNull();
		await pass(78);
		expect(markers()).toBe(round);
		// Reading history from the end of the last summary starts at the message
		// that summary ended on.
		if (round > 1) expect([...reads]).toEqual([lastSummarized]);
		lastSummarized = getLastCompartmentEndMessageId(db, sessionId);
		moveOldBodiesToDisk();
		reads.clear();
	}
}, 60_000);
