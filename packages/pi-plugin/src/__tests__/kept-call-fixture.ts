// Shared fixture for the tests of dropped tool calls that a pass keeps in
// place: a Pi context handler over an in-memory store, driven pass by pass
// with a chosen context usage and model.
import {
	getTagsBySession,
	updateSessionMeta,
	updateTagDropMode,
	updateTagStatus,
} from "@magic-context/core/features/magic-context/storage";
import * as nativeReplay from "@magic-context/core/features/magic-context/storage-native-replay";
import { resetLkgSlotsForTest } from "@magic-context/core/hooks/magic-context/lkg-slot";
import {
	_resetHarnessForTesting,
	setHarness,
} from "@magic-context/core/shared/harness";
import { registerCtxFlushCommand } from "../commands/ctx-flush";
import {
	__test,
	clearContextHandlerSession,
	registerPiContextHandler,
} from "../context-handler";
import { NATIVE_TOOL_REMOVAL_MARKER } from "../native-replay-pi";
import { __setPiHarnessKindForTesting } from "../pi-harness-kind";
import {
	assistantMessage,
	createFakePi,
	createTestDb,
	fakeContext,
	heavyReasoningUsage,
	toolResultMessage,
} from "../test-utils.test";
import { captureProviderRequest } from "./provider-request-capture.fixture";

export type Model = {
	id: string;
	provider: string;
	api: string;
	contextWindow: number;
	maxTokens: number;
};
// Pi's virtual router keeps tool pairs beside reasoning, so dropped calls stay.
export const router: Model = {
	id: "auto",
	provider: "router",
	api: "pi-virtual",
	contextWindow: 100_000,
	maxTokens: 4096,
};
export const codex: Model = {
	...router,
	id: "sol",
	provider: "openai-codex",
	api: "openai-codex-responses",
};
// Signed thinking on this model binds every byte before it.
export const opus: Model = {
	...router,
	id: "claude-opus-5-5",
	provider: "anthropic",
	api: "anthropic-messages",
};
export const CALL = "call-a|fc-a";
export const INPUT = "const a = 42;";

export type Message = Record<string, unknown>;

/** One tool arc: the assistant's call, optionally with its native item, and the result. */
export function arc({
	model = router,
	thinking = true,
	withNative = false,
	custom = false,
	input = INPUT,
	id = CALL,
	time = 2,
	output = "result ".repeat(10),
}: {
	model?: Model;
	thinking?: boolean;
	withNative?: boolean;
	custom?: boolean;
	input?: string;
	id?: string;
	time?: number;
	output?: string;
} = {}): Message[] {
	const [callId, itemId] = id.split("|");
	const args = custom ? { input } : { code: input };
	const item = custom
		? {
				type: "custom_tool_call",
				id: itemId,
				call_id: callId,
				name: "codemode",
				input,
			}
		: {
				type: "function_call",
				id: itemId,
				call_id: callId,
				name: "codemode",
				arguments: JSON.stringify(args),
			};
	return [
		assistantMessage("calling", time, {
			api: model.api,
			provider: model.provider,
			model: model.id,
			usage: heavyReasoningUsage(),
			content: [
				...(thinking
					? [
							{
								type: "thinking",
								thinking: "before call",
								thinkingSignature: "first sig",
							},
						]
					: []),
				{ type: "text", text: "calling" },
				{ type: "toolCall", id, name: "codemode", arguments: args },
			],
			...(withNative
				? {
						providerPayload: {
							type: "openaiResponsesHistory",
							provider: model.provider,
							dt: true,
							items: [item],
						},
					}
				: {}),
		}) as unknown as Message,
		toolResultMessage(id, output, time + 1) as unknown as Message,
	];
}

export const cleanups: Array<() => void> = [];
/** Run and forget the cleanups of every fixture a test created. */
export function runCleanups(): void {
	for (const cleanup of cleanups.splice(0)) cleanup();
}

export function fixture(
	sessionId: string,
	messages: Message[],
	model: Model = router,
	options: Record<string, unknown> = {},
	omp = false,
	databasePath?: string,
) {
	_resetHarnessForTesting();
	const db = createTestDb(databasePath);
	if (omp) {
		_resetHarnessForTesting();
		setHarness("omp");
		__setPiHarnessKindForTesting("omp");
	}
	const fake = createFakePi();
	const results: { prefixBustPermitted: boolean }[] = [];
	const logs: string[] = [];
	let failAfterPipeline: Error | undefined;
	let lastContext: unknown;
	// Fails the pass after the pipeline returned and before its request is
	// published, the way a late refusal or a degraded pass does.
	const restoreResults = __test.setPipelineResultObserverForTests(
		(observed, result) => {
			if (observed !== sessionId) return;
			results.push(result);
			if (failAfterPipeline) {
				const error = failAfterPipeline;
				failAfterPipeline = undefined;
				throw error;
			}
		},
	);
	const restoreLogs = __test.setLkgRecoveryLogObserverForTests((line) =>
		logs.push(line),
	);
	Object.assign(fake.pi, { getAllTools: () => [] });
	const restart = () => {
		clearContextHandlerSession(sessionId);
		registerPiContextHandler(
			fake.pi as never,
			{
				db,
				protectedTags: 0,
				injection: { injectionBudgetTokens: 10_000 },
				scheduler: { executeThresholdPercentage: 80 },
				...options,
			} as never,
		);
	};
	restart();
	registerCtxFlushCommand(fake.pi as never, { db });
	const flush = (flushModel: Model = model) =>
		(
			fake.commands.get("ctx-flush") as {
				handler: (args: string, ctx: unknown) => Promise<void>;
			}
		).handler("", Object.assign(fakeContext(sessionId), { model: flushModel }));
	// Percent 0 is a pass without rebuild permission (unless something else
	// rebuilds); 90 lies in the band where pressure lets a pass rebuild.
	const pass = async (
		percent = 0,
		input: Message[] = messages,
		passModel: Model = model,
		/** The run signal the host hands this pass; aborting it cancels the pass. */
		signal?: AbortSignal,
		/**
		 * Which messages are on the session's branch (the others reach the pass
		 * without a session entry, as a row another extension adds does), and
		 * each one's entry id (by default `entry-<timestamp>`).
		 */
		layout: {
			onBranch?: (message: Message) => boolean;
			idOf?: (message: Message, index: number) => string;
		} = {},
	) => {
		updateSessionMeta(db, sessionId, {
			lastResponseTime: Date.now(),
			cacheTtl: "59m",
			lastContextPercentage: percent,
			lastInputTokens: percent * 1000,
		});
		const fresh = structuredClone(input);
		const idOf =
			layout.idOf ?? ((message: Message) => `entry-${message.timestamp}`);
		const onBranch = fresh.flatMap((message, index) =>
			(layout.onBranch ?? (() => true))(message)
				? [{ message, id: idOf(message, index) }]
				: [],
		);
		const ctx = fakeContext(
			sessionId,
			process.cwd(),
			onBranch.map((entry) => entry.id),
			onBranch.map((entry) => entry.message) as never,
		);
		lastContext = ctx;
		const branch = ctx.sessionManager.getBranch().map((entry, index, all) => ({
			...entry,
			parentId: all[index - 1]?.id ?? null,
		}));
		Object.assign(ctx.sessionManager, {
			getBranch: () => branch,
			getEntry: (id: string) => branch.find((entry) => entry.id === id),
		});
		Object.assign(ctx, {
			model: passModel,
			getSystemPrompt: () => "complete synthetic system",
			getContextUsage: () => ({
				percent,
				tokens: percent * 1000,
				contextWindow: passModel.contextWindow,
			}),
		});
		const handler = fake.handlers.get("context") as (
			event: unknown,
			ctx: unknown,
		) => Promise<{ messages: Message[] } | undefined>;
		const result = await handler(
			{ messages: fresh, ...(signal ? { signal } : {}) },
			ctx,
		);
		await new Promise<void>((resolve) => setImmediate(resolve));
		if (!result) throw new Error("Missing context result");
		return result.messages;
	};
	// The real request check (the host's provider-request fence) over a
	// request built from `served` by Pi's own Anthropic serializer, for the
	// context of the last pass; undefined when the check stopped it.
	const check = async (served: Message[]) => {
		const fence = fake.handlers.get("before_provider_request") as (
			event: unknown,
			ctx: unknown,
		) => unknown;
		return captureProviderRequest({
			model: {
				...model,
				name: model.id,
				baseUrl: "https://api.anthropic.com",
				reasoning: true,
				input: ["text", "image"],
				cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
			} as never,
			systemPrompt: "complete synthetic system",
			messages: served as never,
			tools: [],
			beforeRequest: async (payload) => {
				const event = { payload };
				await fence(event, lastContext);
				return event.payload;
			},
		});
	};
	/** Send another host event to its handler, in the context of the last pass. */
	const emit = async (name: string, event: unknown): Promise<unknown> => {
		const handler = fake.handlers.get(name);
		if (!handler) throw new Error(`Missing ${name} handler`);
		return (handler as (event: unknown, ctx: unknown) => unknown)(
			event,
			lastContext,
		);
	};
	const tag = (call = CALL) => {
		const row = getTagsBySession(db, sessionId).find(
			(candidate) => candidate.type === "tool" && candidate.messageId === call,
		);
		if (!row) throw new Error(`Missing tool tag for ${call}`);
		return row;
	};
	cleanups.push(() => {
		restoreResults();
		restoreLogs();
		clearContextHandlerSession(sessionId);
		resetLkgSlotsForTest();
		db.close();
		__setPiHarnessKindForTesting(undefined);
		_resetHarnessForTesting();
	});
	return {
		db,
		pass,
		flush,
		restart,
		check,
		emit,
		tag,
		results,
		logs,
		permitted: () => results.at(-1)?.prefixBustPermitted,
		failNextAfterPipeline: (error: Error = new Error("forced failure")) => {
			failAfterPipeline = error;
		},
		// Marks the call dropped in full mode, with its removal recorded on an
		// earlier pass whose model could remove it.
		dropRemoved: (call = CALL) => {
			const row = tag(call);
			updateTagStatus(db, sessionId, row.tagNumber, "dropped");
			updateTagDropMode(db, sessionId, row.tagNumber, "full");
			nativeReplay.saveNativeToolInputs(
				db,
				sessionId,
				new Map([[call, NATIVE_TOOL_REMOVAL_MARKER]]),
			);
			return row.tagNumber;
		},
		// Stores a dropped row for the call with the given replay mode, as an
		// earlier pass or release left it.
		setDropped: (
			call: string,
			mode: "full" | "truncated" | "skeleton_real" | "skeleton_stripped",
		) => {
			const row = tag(call);
			updateTagStatus(db, sessionId, row.tagNumber, "dropped");
			updateTagDropMode(db, sessionId, row.tagNumber, mode);
			return row.tagNumber;
		},
		// Makes the next pass a HARD fold: with no cached history head, it renders
		// the head again and rebuilds the cached prefix.
		forceFold: () =>
			db
				.prepare(
					"UPDATE session_meta SET cached_m0_bytes = NULL, cached_m1_bytes = NULL WHERE session_id = ?",
				)
				.run(sessionId),
		// The recorded native tool inputs, in the order the document stores them.
		records: (): Array<[string, string]> => {
			const row = db
				.prepare(
					"SELECT trailing_blank_decisions FROM session_meta WHERE session_id = ?",
				)
				.get(sessionId) as { trailing_blank_decisions: string | null } | null;
			if (!row?.trailing_blank_decisions) return [];
			const doc = JSON.parse(row.trailing_blank_decisions) as {
				piNative?: { toolInputs?: Record<string, string> };
			};
			return Object.entries(doc.piNative?.toolInputs ?? {});
		},
	};
}

export function argsOf(messages: Message[], id = CALL) {
	for (const message of messages) {
		if (message.role !== "assistant" || !Array.isArray(message.content))
			continue;
		for (const part of message.content as Message[])
			if (part.type === "toolCall" && part.id === id) return part.arguments;
	}
	return undefined;
}

export function nativeItem(
	messages: Message[],
	id = CALL,
): Message | undefined {
	for (const message of messages) {
		const payload = message.providerPayload as
			| { type?: unknown; items?: Message[] }
			| undefined;
		if (payload?.type !== "openaiResponsesHistory" || !payload.items) continue;
		const item = payload.items.find(
			(entry) => entry.call_id === id.split("|")[0],
		);
		if (item) return item;
	}
	return undefined;
}

export function resultOf(messages: Message[], id = CALL) {
	return messages.find((message) => message.toolCallId === id)?.content;
}

/** Both representations of the call a request carries. */
export function callForm(messages: Message[]) {
	return { args: argsOf(messages), item: nativeItem(messages) };
}

export const marker = (tag: number) => ({ dropped: `[dropped §${tag}§]` });
