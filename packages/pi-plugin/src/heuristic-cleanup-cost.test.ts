import { beforeAll, describe, expect, it, spyOn } from "bun:test";
import { rmSync } from "node:fs";
import { getTagsBySession } from "@magic-context/core/features/magic-context/storage";
import { getNativeReplayState } from "@magic-context/core/features/magic-context/storage-native-replay";
import {
	clearSessionMetaFixtureFault,
	rejectSessionMetaCollectionWrites,
} from "../../plugin/src/features/magic-context/__tests__/session-meta-faults";
import { runHeuristicCostFixture } from "./__tests__/heuristic-cost-fixture";
import {
	clearContextHandlerSession,
	registerPiContextHandler,
} from "./context-handler";
import { NATIVE_TOOL_REMOVAL_MARKER } from "./native-replay-pi";
import * as nativeReplayState from "./native-replay-state-pi";
import {
	authorizePiToolRemoval,
	preparePiToolRemovalMeasurements,
} from "./native-replay-state-pi";
import {
	assistantToolCall,
	createFakePi,
	createTestDb,
	fakeContext,
	toolResultMessage,
	userMessage,
} from "./test-utils.test";

describe("heuristic cleanup cost", () => {
	let fixture: ReturnType<typeof runHeuristicCostFixture>;
	beforeAll(() => {
		fixture = runHeuristicCostFixture();
		rmSync(fixture.root, { recursive: true, force: true });
	}, 30_000);

	it("preserves baseline served bytes and every tag row, and records removals only for the dropped calls", () => {
		expect(fixture.result.droppedTools).toBe(48);
		expect(fixture.result.droppedInjections).toBe(10);
		expect(fixture.result.deduplicatedTools).toBe(0);
		// Captured from the unoptimized implementation on this same synthetic
		// fixture, not derived from the current algorithm's expected output. The
		// replay envelope was recaptured when measuring stopped recording
		// removals for the 82 measured calls the drop keeps; it now holds the
		// historic inputs plus a removal for each of the 48 dropped calls.
		expect(fixture.hashes).toEqual({
			wire: "dababe9fb0e5588781555ed7f6728e316572d12fc4edb9867b86fa16adb066b4",
			tags: "cdbc566f2e0f69db95dfa9b78f45d7b8e49298bb31936497ee27515a3efff284",
			replay:
				"c8704fba55ab40617196ff179633a234e7d147ce291c7acb4dd24c314a31dec5",
		});
		const recorded = Object.entries(
			(
				JSON.parse(fixture.replayDocument) as {
					piNative: { toolInputs: Record<string, string> };
				}
			).piNative.toolInputs,
		).flatMap(([id, input]) =>
			input === NATIVE_TOOL_REMOVAL_MARKER ? [id] : [],
		);
		const dropped = (
			JSON.parse(fixture.tagState) as {
				type: string;
				status: string;
				messageId: string;
			}[]
		).flatMap((tag) =>
			tag.type === "tool" && tag.status === "dropped" ? [tag.messageId] : [],
		);
		expect(recorded.sort()).toEqual(dropped.sort());
		expect(recorded).toHaveLength(48);
	});

	it("merges native removal markers once after measuring 130 visible tool arcs", () => {
		expect(fixture.steps.nativeDocumentWrites?.calls).toBe(1);
		expect(fixture.steps.measureReclaim?.calls).toBe(130);
		expect(fixture.steps.dropTargets?.calls).toBe(48);
		expect(fixture.autocommitDocumentWrites).toBe(0);
		expect(fixture.nativeChunkWrites).toBeGreaterThan(0);
		// Cleanup runs in one write transaction, as in the context handler. Each
		// of the 48 tool decisions and the injection cleanup commit a savepoint
		// before touching the transcript. The normalized native document adds one
		// savepoint when the batch flushes its removal markers.
		expect(fixture.transactions - fixture.readTransactions).toBe(1);
		expect(fixture.savepoints).toBe(50);
		// The full snapshot is shared with Channel-1 accounting. Heuristics do
		// not re-read it for each tool or perform any per-drop tag query.
		expect(fixture.steps.tagQueries?.calls).toBe(1);
	});

	it("retains per-call fail-closed authorization when the preparation write fails", () => {
		const db = createTestDb();
		try {
			const saved = new Map<string, string>();
			const args = {
				db,
				sessionId: "batch-failure",
				callIds: ["a", "b"],
				saved,
				canApply: true,
			};
			rejectSessionMetaCollectionWrites(
				db,
				"trailing_blank_decisions",
				"reject_native",
				{ error: "rejected" },
			);
			preparePiToolRemovalMeasurements(args);
			expect([...saved]).toEqual([]);
			expect([...getNativeReplayState(db, args.sessionId).toolInputs]).toEqual(
				[],
			);
			expect(authorizePiToolRemoval({ ...args, callId: "a" })).toBe("defer");
			clearSessionMetaFixtureFault(db, "reject_native");
			preparePiToolRemovalMeasurements({ ...args, canApply: false });
			expect([...saved]).toEqual([]);
			preparePiToolRemovalMeasurements(args);
			expect([...saved]).toEqual([
				["a", NATIVE_TOOL_REMOVAL_MARKER],
				["b", NATIVE_TOOL_REMOVAL_MARKER],
			]);
			expect([...getNativeReplayState(db, args.sessionId).toolInputs]).toEqual([
				...saved,
			]);
		} finally {
			db.close();
		}
	});

	it("records no removal in the Pi context execute pass for the calls the emergency drop measures but keeps", async () => {
		const db = createTestDb();
		const fake = createFakePi();
		const sessionId = "cost-context-wiring";
		const prepare = spyOn(
			nativeReplayState,
			"preparePiToolRemovalMeasurements",
		);
		// Each measured call asks whether it could be removed; this shows the
		// emergency measurement ran over all 22 calls on this pass.
		const probe = spyOn(nativeReplayState, "probePiToolRemoval");
		try {
			registerPiContextHandler(fake.pi as never, {
				db,
				heuristics: {},
				scheduler: { executeThresholdPercentage: 80 },
			});
			const messages = [
				userMessage("start", 0),
				...Array.from({ length: 22 }, (_, i) => [
					assistantToolCall(
						`call-${i}`,
						"ctx_note",
						{ action: `note-${i}` },
						i * 2 + 1,
					),
					toolResultMessage(`call-${i}`, "output ".repeat(100), i * 2 + 2),
				]).flat(),
				userMessage("continue", 50),
			];
			const handler = fake.handlers.get("context") as (
				event: { messages: never[] },
				ctx: never,
			) => Promise<unknown>;
			await handler({ messages: messages as never[] }, {
				...fakeContext(
					sessionId,
					process.cwd(),
					messages.map((_, i) => `entry-${i}`),
					messages,
				),
				model: {
					id: "cost-fixture",
					api: "anthropic-messages",
					provider: "anthropic",
					contextWindow: 100_000,
				},
				getContextUsage: () => ({
					percent: 90,
					tokens: 90_000,
					contextWindow: 100_000,
				}),
			} as never);
			// The emergency drop measures all 22 calls here and drops none of them.
			// Only a call the drop chooses records its removal.
			expect(new Set(probe.mock.calls.map(([args]) => args.callId))).toEqual(
				new Set(Array.from({ length: 22 }, (_, i) => `call-${i}`)),
			);
			expect(prepare).not.toHaveBeenCalled();
			const dropped = getTagsBySession(db, sessionId)
				.filter((tag) => tag.type === "tool" && tag.status === "dropped")
				.map((tag) => tag.messageId)
				.sort();
			expect(dropped).toEqual([]);
			expect(
				[...getNativeReplayState(db, sessionId).toolInputs.keys()].sort(),
			).toEqual(dropped);
		} finally {
			prepare.mockRestore();
			probe.mockRestore();
			clearContextHandlerSession(sessionId);
			db.close();
		}
	});
});
