import { beforeEach, describe, expect, it } from "bun:test";
import {
	getOrCreateSessionMeta,
	updateSessionMeta,
} from "@magic-context/core/features/magic-context/storage";
import {
	clearPersistedNoteNudge,
	getPersistedNoteNudge,
	getPersistedTodoSyntheticAnchor,
} from "@magic-context/core/features/magic-context/storage-meta";
import { computeSyntheticCallId } from "@magic-context/core/hooks/magic-context/todo-view";
import { closeQuietly } from "@magic-context/core/shared/sqlite-helpers";

import { injectSyntheticTodowriteForPi } from "./pi-todo-inject";
import {
	assistantMessage,
	assistantToolCall,
	createTestDb,
} from "./test-utils.test";
import {
	capturePiTodowriteArgsIfCompatible,
	capturePiTodowriteMessageIfCompatible,
	createPiTodosCompleteTrigger,
} from "./todo-capture-pi";
import {
	__resetTodoSnapshotsForTests,
	getTodoSnapshot,
	renderTodowriteCall,
} from "./tools/todo-view-pi";
import { createTodowriteTool } from "./tools/todowrite";

const identityTheme = {
	fg: (_color: string, text: string) => text,
	bold: (text: string) => text,
} as never;

beforeEach(() => {
	__resetTodoSnapshotsForTests();
});

describe("Pi todowrite capture at execution", () => {
	const sessionId = "ses-execute-todo";
	const ctx = { sessionManager: { getSessionId: () => sessionId } } as never;
	const active = [
		{ content: "Keep working", status: "in_progress", priority: "high" },
	] as const;
	const terminal = [
		{ content: "Done", status: "completed", priority: "high" },
		{ content: "No longer needed", status: "cancelled", priority: "low" },
	] as const;

	it.each([
		{
			mode: "primary",
			enabled: true,
			isSubagent: false,
			compactionOff: false,
			persist: true,
			trigger: true,
		},
		{
			mode: "subagent",
			enabled: true,
			isSubagent: true,
			compactionOff: false,
			persist: false,
			trigger: false,
		},
		{
			mode: "disabled",
			enabled: false,
			isSubagent: false,
			compactionOff: false,
			persist: false,
			trigger: false,
		},
		{
			mode: "compaction off",
			enabled: true,
			isSubagent: false,
			compactionOff: true,
			persist: true,
			trigger: false,
		},
	])("applies snapshot and note policy in $mode mode", async (policy) => {
		const db = createTestDb();
		const overlayUpdates: Array<string | undefined> = [];
		try {
			updateSessionMeta(db, sessionId, { isSubagent: policy.isSubagent });
			const tool = createTodowriteTool({
				db,
				todowriteEnabled: policy.enabled,
				compactionOff: policy.compactionOff,
				todoOverlay: { update: (id) => overlayUpdates.push(id) },
				onTodosComplete: createPiTodosCompleteTrigger(db),
			});
			const result = await tool.execute(
				"mounted-call",
				{ todos: [...terminal] },
				undefined,
				undefined,
				ctx,
			);
			expect(result.content).toEqual([
				{ type: "text", text: JSON.stringify(terminal, null, 2) },
			]);
			expect(getOrCreateSessionMeta(db, sessionId).lastTodoState).toBe(
				policy.persist ? JSON.stringify(terminal) : "",
			);
			expect(getPersistedNoteNudge(db, sessionId).triggerPending).toBe(
				policy.trigger,
			);
			expect(overlayUpdates).toEqual(policy.enabled ? [sessionId] : []);
		} finally {
			closeQuietly(db);
		}
	});

	it("does not guess at the session if the execute context cannot identify it", async () => {
		const db = createTestDb();
		try {
			const tool = createTodowriteTool({
				db,
				todowriteEnabled: true,
				compactionOff: false,
			});
			for (const missing of [
				{},
				{ sessionManager: {} },
				{ sessionManager: { getSessionId: () => "" } },
			]) {
				const result = await tool.execute(
					"unknown-session",
					{ todos: [...active] },
					undefined,
					undefined,
					missing as never,
				);
				expect(result.details?.todos).toEqual(active);
			}
			expect(db.prepare("SELECT session_id FROM session_meta").all()).toEqual(
				[],
			);
		} finally {
			closeQuietly(db);
		}
	});

	it("direct event plus execution preserves the snapshot and actual synthetic pair", async () => {
		const db = createTestDb();
		try {
			const deps = { db, todowriteEnabled: true };
			const render = () => {
				const { lastTodoState } = getOrCreateSessionMeta(db, sessionId);
				return injectSyntheticTodowriteForPi({
					db,
					sessionId,
					lastTodoState,
					isSubagent: false,
					isCacheBusting: true,
					messages: [
						assistantMessage("continue", 1, { responseId: "resp_todo" }),
					],
				});
			};
			capturePiTodowriteArgsIfCompatible({
				...deps,
				sessionId,
				todos: active,
				persist: true,
				toolCallId: "direct",
			});
			const eventOnly = render();
			expect(getPersistedTodoSyntheticAnchor(db, sessionId)?.callId).toBe(
				computeSyntheticCallId(JSON.stringify(active)),
			);
			await createTodowriteTool({ ...deps, compactionOff: false }).execute(
				"direct",
				{ todos: [...active] },
				undefined,
				undefined,
				ctx,
			);
			expect(getOrCreateSessionMeta(db, sessionId).lastTodoState).toBe(
				JSON.stringify(active),
			);
			expect(render()).toEqual(eventOnly);
			expect(getPersistedNoteNudge(db, sessionId).triggerPending).toBe(false);
		} finally {
			closeQuietly(db);
		}
	});

	it("does not rearm the completion note for the same direct tool call", async () => {
		const db = createTestDb();
		try {
			const onTodosComplete = createPiTodosCompleteTrigger(db);
			const tool = createTodowriteTool({
				db,
				todowriteEnabled: true,
				compactionOff: false,
				onTodosComplete,
			});
			onTodosComplete(sessionId, "direct");
			expect(getPersistedNoteNudge(db, sessionId).triggerPending).toBe(true);
			clearPersistedNoteNudge(db, sessionId);
			await tool.execute(
				"direct",
				{ todos: [...terminal] },
				undefined,
				undefined,
				ctx,
			);
			expect(getPersistedNoteNudge(db, sessionId).triggerPending).toBe(false);

			await tool.execute(
				"mounted",
				{ todos: [...terminal] },
				undefined,
				undefined,
				ctx,
			);
			expect(getPersistedNoteNudge(db, sessionId).triggerPending).toBe(true);
			clearPersistedNoteNudge(db, sessionId);
			onTodosComplete(sessionId, "mounted");
			expect(getPersistedNoteNudge(db, sessionId).triggerPending).toBe(false);
		} finally {
			closeQuietly(db);
		}
	});
});

describe("Pi todowrite capture compatibility", () => {
	it("tool_execution_start capture seeds the render cache for compatible payloads", () => {
		const db = createTestDb();
		try {
			const captured = capturePiTodowriteArgsIfCompatible({
				db,
				sessionId: "ses-args-cache",
				todos: [{ content: "Build", status: "in_progress" }],
				todowriteEnabled: true,
				persist: true,
				toolCallId: "call-cache",
			});

			expect(captured).toBe(true);
			expect(
				renderTodowriteCall({}, identityTheme, {
					toolCallId: "call-cache",
				} as never).render(80)[0],
			).toContain("Todos — 1 active");
		} finally {
			closeQuietly(db);
		}
	});

	it("tool_execution_start capture ignores foreign status values", () => {
		const db = createTestDb();
		const previousState =
			'[{"content":"Keep","status":"pending","priority":"medium"}]';
		let overlayUpdates = 0;
		try {
			updateSessionMeta(db, "ses-args", { lastTodoState: previousState });

			const captured = capturePiTodowriteArgsIfCompatible({
				db,
				sessionId: "ses-args",
				todos: [{ content: "Foreign", status: "done" }],
				todowriteEnabled: true,
				todoOverlay: { update: () => overlayUpdates++ },
				persist: true,
				toolCallId: "call-foreign",
			});

			expect(captured).toBe(false);
			expect(getOrCreateSessionMeta(db, "ses-args").lastTodoState).toBe(
				previousState,
			);
			expect(getTodoSnapshot("ses-args").todos).toEqual([]);
			expect(overlayUpdates).toBe(0);
			expect(
				renderTodowriteCall({}, identityTheme, {
					toolCallId: "call-foreign",
				} as never).render(80)[0],
			).toContain("Todos — 0 active");
		} finally {
			closeQuietly(db);
		}
	});

	it("message_end capture ignores foreign status values", () => {
		const db = createTestDb();
		const previousState =
			'[{"content":"Keep","status":"pending","priority":"medium"}]';
		let overlayUpdates = 0;
		try {
			updateSessionMeta(db, "ses-message-status", {
				lastTodoState: previousState,
			});

			const captured = capturePiTodowriteMessageIfCompatible({
				db,
				sessionId: "ses-message-status",
				message: assistantToolCall("call-1", "todowrite", {
					todos: [{ content: "Foreign", status: "done" }],
				}),
				todowriteEnabled: true,
				todoOverlay: { update: () => overlayUpdates++ },
				persist: true,
			});

			expect(captured).toBe(false);
			expect(
				getOrCreateSessionMeta(db, "ses-message-status").lastTodoState,
			).toBe(previousState);
			expect(getTodoSnapshot("ses-message-status").todos).toEqual([]);
			expect(overlayUpdates).toBe(0);
		} finally {
			closeQuietly(db);
		}
	});

	it("message_end capture ignores absent or non-array todos", () => {
		const db = createTestDb();
		const previousState =
			'[{"content":"Keep","status":"pending","priority":"medium"}]';
		let overlayUpdates = 0;
		try {
			updateSessionMeta(db, "ses-message-shape", {
				lastTodoState: previousState,
			});

			expect(
				capturePiTodowriteMessageIfCompatible({
					db,
					sessionId: "ses-message-shape",
					message: assistantToolCall("call-1", "todowrite", {}),
					todowriteEnabled: true,
					todoOverlay: { update: () => overlayUpdates++ },
					persist: true,
				}),
			).toBe(false);
			expect(
				capturePiTodowriteMessageIfCompatible({
					db,
					sessionId: "ses-message-shape",
					message: assistantToolCall("call-2", "todowrite", {
						todos: { content: "Not an array", status: "pending" },
					}),
					todowriteEnabled: true,
					todoOverlay: { update: () => overlayUpdates++ },
					persist: true,
				}),
			).toBe(false);

			expect(
				getOrCreateSessionMeta(db, "ses-message-shape").lastTodoState,
			).toBe(previousState);
			expect(getTodoSnapshot("ses-message-shape").todos).toEqual([]);
			expect(overlayUpdates).toBe(0);
		} finally {
			closeQuietly(db);
		}
	});

	it("capture ignores priorities outside Pi's todowrite enum", () => {
		// The shared normalizer keeps any priority string, as OpenCode does, but
		// Pi's own todowrite refuses this call, so the snapshot must not change.
		const db = createTestDb();
		const previousState =
			'[{"content":"Keep","status":"pending","priority":"medium"}]';
		const todos = [
			{ content: "Hotfix", status: "pending", priority: "urgent" },
		];
		let overlayUpdates = 0;
		try {
			updateSessionMeta(db, "ses-priority", { lastTodoState: previousState });

			expect(
				capturePiTodowriteArgsIfCompatible({
					db,
					sessionId: "ses-priority",
					todos,
					todowriteEnabled: true,
					todoOverlay: { update: () => overlayUpdates++ },
					persist: true,
					toolCallId: "call-priority",
				}),
			).toBe(false);
			expect(
				capturePiTodowriteMessageIfCompatible({
					db,
					sessionId: "ses-priority",
					message: assistantToolCall("call-1", "todowrite", { todos }),
					todowriteEnabled: true,
					todoOverlay: { update: () => overlayUpdates++ },
					persist: true,
				}),
			).toBe(false);

			expect(getOrCreateSessionMeta(db, "ses-priority").lastTodoState).toBe(
				previousState,
			);
			expect(getTodoSnapshot("ses-priority").todos).toEqual([]);
			expect(overlayUpdates).toBe(0);
		} finally {
			closeQuietly(db);
		}
	});

	it("message_end capture preserves interop for compatible foreign todowrite payloads", () => {
		const db = createTestDb();
		let overlayUpdates = 0;
		const todos = [{ content: "Interop", status: "pending", priority: "high" }];
		try {
			const captured = capturePiTodowriteMessageIfCompatible({
				db,
				sessionId: "ses-message-valid",
				message: assistantToolCall("call-1", "todowrite", { todos }),
				todowriteEnabled: true,
				todoOverlay: { update: () => overlayUpdates++ },
				persist: true,
			});

			expect(captured).toBe(true);
			expect(
				getOrCreateSessionMeta(db, "ses-message-valid").lastTodoState,
			).toBe('[{"content":"Interop","status":"pending","priority":"high"}]');
			expect(getTodoSnapshot("ses-message-valid").todos).toEqual(todos);
			expect(overlayUpdates).toBe(1);
		} finally {
			closeQuietly(db);
		}
	});
});
