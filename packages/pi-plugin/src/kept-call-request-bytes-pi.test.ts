// What a session sends must not change for sessions this change does not
// concern, and must change only in the arguments of kept calls for the ones
// it does. This replays two corpora of passes through the Pi context handler
// and compares every returned request with the request 0.49.95 returned for
// the same pass, recorded in fixtures/kept-call-0.49.95-request-hashes.json.
//
// Each recorded pass has two digests: one of the whole request, and one of
// its "shape", the request with every tool call's arguments and every native
// tool item's input replaced by a placeholder. A pass not listed in
// CHANGED_PASSES must match the whole-request digest. A listed pass must match
// the shape digest and differ in the whole request: it changes only in those
// argument positions, and every call it carries has the arguments the model
// wrote in both of its copies (the tool call's arguments and its native tool
// item's input), except calls its entry names as keeping the marker.
//
// To record the digests, run this file in a checkout of 0.49.95 with
// MC_RECORD_KEPT_CALL_BASELINE=<output path>; it imports nothing newer.
import { describe, expect, it } from "bun:test";
import { createHash } from "node:crypto";
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import {
	getTagsBySession,
	queuePendingOp,
	updateSessionMeta,
	updateTagDropMode,
	updateTagStatus,
} from "@magic-context/core/features/magic-context/storage";
import { saveNativeToolInputs } from "@magic-context/core/features/magic-context/storage-native-replay";
import { updateReplayDocument } from "@magic-context/core/features/magic-context/storage-replay-document";
import { resetLkgSlotsForTest } from "@magic-context/core/hooks/magic-context/lkg-slot";
import {
	_resetHarnessForTesting,
	setHarness,
} from "@magic-context/core/shared/harness";
import { registerCtxFlushCommand } from "./commands/ctx-flush";
import {
	__test,
	clearContextHandlerSession,
	registerPiContextHandler,
} from "./context-handler";
import { NATIVE_TOOL_REMOVAL_MARKER } from "./native-replay-pi";
import { __setPiHarnessKindForTesting } from "./pi-harness-kind";
import { publishPiServedNumbers } from "./pi-served-identities";
import {
	assistantMessage,
	createFakePi,
	createTestDb,
	fakeContext,
	toolResultMessage,
	userMessage,
} from "./test-utils.test";

type Message = Record<string, unknown>;
type Passes = Record<string, Message[]>;

const BASELINE = join(
	import.meta.dir,
	"fixtures/kept-call-0.49.95-request-hashes.json",
);

const sha = (value: unknown) =>
	createHash("sha256").update(JSON.stringify(value)).digest("hex").slice(0, 32);

/** The request with every tool call's arguments and native input masked. */
function shapeOf(messages: Message[]): unknown {
	return messages.map((message) => {
		const content = Array.isArray(message.content)
			? (message.content as Message[]).map((part) =>
					part?.type === "toolCall"
						? { ...part, arguments: "<arguments>" }
						: part,
				)
			: message.content;
		const payload = message.providerPayload as
			| { items?: Message[] }
			| null
			| undefined;
		const items = Array.isArray(payload?.items)
			? payload.items.map((item) =>
					item?.type === "function_call"
						? { ...item, arguments: "<input>" }
						: item?.type === "custom_tool_call"
							? { ...item, input: "<input>" }
							: item,
				)
			: undefined;
		return {
			...message,
			content,
			...(items ? { providerPayload: { ...payload, items } } : {}),
		};
	});
}

/** Calls a request carries without the arguments the model wrote. */
function nonRealArguments(messages: Message[]): string[] {
	const found: string[] = [];
	for (const message of messages) {
		for (const part of Array.isArray(message.content)
			? (message.content as Message[])
			: []) {
			const args = part?.arguments as Record<string, unknown> | undefined;
			if (part?.type === "toolCall" && typeof args?.dropped === "string")
				found.push(`${part.id}: marker arguments`);
		}
		const payload = message.providerPayload as
			| { items?: Message[] }
			| undefined;
		for (const item of Array.isArray(payload?.items) ? payload.items : []) {
			if (
				item?.type === "function_call" &&
				(item.arguments === NATIVE_TOOL_REMOVAL_MARKER ||
					String(item.arguments).includes('"dropped"'))
			)
				found.push(`${item.call_id}: native removal or marker`);
			if (item?.type === "custom_tool_call" && item.input === "")
				found.push(`${item.call_id}: empty native input`);
		}
	}
	return found;
}

// ---------------------------------------------------------------------------
// Corpus 1: sessions with dropped tool calls, on models that remove the pair
// and on models that keep it (the router and Anthropic's own API), including
// sessions an older release served with the marker, removal records that
// cannot be read, and `/ctx-flush` on a model that keeps the pair.

const codex = {
	id: "diff-codex",
	api: "openai-codex-responses",
	provider: "openai-codex",
	contextWindow: 100_000,
	compat: {
		requiresReasoningContentForAllAssistantTurns: false,
		requiresReasoningContentForToolCalls: false,
	},
};
const router = {
	id: "auto",
	api: "pi-virtual",
	provider: "router",
	contextWindow: 100_000,
};
const anthropic = {
	id: "claude-diff",
	api: "anthropic-messages",
	provider: "anthropic",
	contextWindow: 100_000,
};

const CALLS = 30;
const code = (n: number) =>
	`const v${n} = await run(${n});\n`.repeat(8 + (n % 5));

function keptCallHistory(native: boolean) {
	const messages: Message[] = [userMessage("start", 1) as Message];
	for (let n = 0; n < CALLS; n++) {
		const id = `call-${n}|fc-${n}`;
		messages.push(
			assistantMessage(`step ${n}`, 2 + n * 2, {
				api: codex.api,
				provider: codex.provider,
				model: codex.id,
				content: [
					{
						type: "thinking",
						thinking: `plan ${n}`,
						thinkingSignature: `sig-${n}`,
					},
					{ type: "text", text: `step ${n}` },
					{
						type: "toolCall",
						id,
						name: "codemode",
						arguments: { code: code(n) },
					},
				],
				...(native
					? {
							providerPayload: {
								type: "openaiResponsesHistory",
								provider: codex.provider,
								dt: true,
								items: [
									{
										type: "reasoning",
										encrypted_content: `cipher-${n}`,
										summary: [{ type: "summary_text", text: `plan ${n}` }],
									},
									{
										type: "message",
										role: "assistant",
										content: [{ type: "output_text", text: `step ${n}` }],
									},
									{
										type: n % 2 ? "custom_tool_call" : "function_call",
										id: `fc-${n}`,
										call_id: `call-${n}`,
										name: "codemode",
										...(n % 2
											? { input: code(n) }
											: { arguments: JSON.stringify({ code: code(n) }) }),
									},
								],
							},
						}
					: {}),
			}) as Message,
			toolResultMessage(id, `output ${n} `.repeat(150), 3 + n * 2) as Message,
		);
	}
	messages.push(userMessage("continue", 1000) as Message);
	return messages;
}

function keptCallSession(sessionId: string, native: boolean) {
	const db = createTestDb();
	const fake = createFakePi();
	clearContextHandlerSession(sessionId);
	registerPiContextHandler(
		fake.pi as never,
		{
			db,
			heuristics: { clearReasoningAge: 100 },
			scheduler: { executeThresholdPercentage: 80 },
		} as never,
	);
	const pass = async (model: Record<string, unknown>, percent = 0) => {
		updateSessionMeta(db, sessionId, {
			lastResponseTime: 1_800_000_000_000,
			cacheTtl: "59m",
		});
		const messages = keptCallHistory(native);
		const handler = fake.handlers.get("context") as (
			event: { messages: never[] },
			ctx: never,
		) => Promise<{ messages: Message[] } | undefined>;
		const result = await handler({ messages: messages as never[] }, {
			...fakeContext(
				sessionId,
				process.cwd(),
				messages.map((_, index) => `entry-${index}`),
				messages as never,
			),
			model,
			getContextUsage: () => ({
				percent,
				tokens: percent * 1000,
				contextWindow: 100_000,
			}),
		} as never);
		if (!result) throw new Error("Missing context result");
		return result.messages;
	};
	const toolTags = () =>
		getTagsBySession(db, sessionId)
			.filter((tag) => tag.type === "tool")
			.sort((a, b) => a.tagNumber - b.tagNumber);
	const queueOldest = () => {
		for (const tag of toolTags().slice(0, 6))
			queuePendingOp(db, sessionId, tag.tagNumber, "drop");
	};
	registerCtxFlushCommand(fake.pi as never, { db });
	const flush = () =>
		(
			fake.commands.get("ctx-flush") as {
				handler: (args: string, ctx: unknown) => Promise<void>;
			}
		).handler("", fakeContext(sessionId));
	// Removals recorded and `full` rows for the six oldest calls: the store an
	// older release leaves while it serves those calls with the marker on a
	// model that keeps the pair.
	const seedServedMarkers = () => {
		const removals = new Map<string, string>();
		for (const tag of toolTags().slice(0, 6)) {
			updateTagStatus(db, sessionId, tag.tagNumber, "dropped");
			updateTagDropMode(db, sessionId, tag.tagNumber, "full");
			if (tag.messageId)
				removals.set(tag.messageId, NATIVE_TOOL_REMOVAL_MARKER);
		}
		saveNativeToolInputs(db, sessionId, removals);
	};
	return {
		db,
		pass,
		toolTags,
		queueOldest,
		flush,
		seedServedMarkers,
		close: () => {
			clearContextHandlerSession(sessionId);
			db.close();
		},
	};
}

async function keptCallCorpus(): Promise<Passes> {
	const out: Passes = {};
	for (const harness of ["pi", "omp"] as const) {
		__setPiHarnessKindForTesting(harness);
		for (const native of [false, true]) {
			const shape = `${harness}${native ? "+native" : ""}`;
			const run = async (
				name: string,
				steps: (
					s: ReturnType<typeof keptCallSession>,
				) => Array<[string, () => Promise<Message[] | void>]>,
			) => {
				const session = keptCallSession(`bytes-${shape}-${name}`, native);
				try {
					for (const [label, step] of steps(session)) {
						const messages = await step();
						if (messages) out[`kept-call|${shape}|${name}|${label}`] = messages;
					}
				} finally {
					session.close();
				}
			};
			// Drops on a model that removes the pair.
			await run("removing-model", (s) => [
				["first", () => s.pass(codex)],
				["queue", async () => s.queueOldest()],
				["defer", () => s.pass(codex)],
				["bust", () => s.pass(codex, 90)],
				["defer after bust", () => s.pass(codex)],
			]);
			// Drops on models that keep the pair beside reasoning.
			await run("keep-arcs-model", (s) => [
				["first", () => s.pass(router)],
				["queue", async () => s.queueOldest()],
				["defer", () => s.pass(router)],
				["bust", () => s.pass(router, 90)],
				["defer after bust", () => s.pass(router)],
				["anthropic", () => s.pass(anthropic)],
				["anthropic bust", () => s.pass(anthropic, 90)],
			]);
			// Drops removed on a removing model, then a model that keeps the pair.
			await run("removed-then-keep-arcs", (s) => [
				["first", () => s.pass(codex)],
				["queue", async () => s.queueOldest()],
				["bust", () => s.pass(codex, 90)],
				["router", () => s.pass(router)],
				["router again", () => s.pass(router)],
				["codex again", () => s.pass(codex)],
			]);
			// Removals recorded on a removing model and `full` rows, the store an
			// older release leaves while it serves those calls with the marker on
			// a model that keeps the pair.
			await run("serving-markers", (s) => [
				["first", () => s.pass(router)],
				["seed", async () => s.seedServedMarkers()],
				["defer", () => s.pass(router)],
				["defer again", () => s.pass(router)],
				["bust", () => s.pass(router, 90)],
				["defer after bust", () => s.pass(router)],
			]);
			// The same on Anthropic's own API.
			await run("serving-markers-anthropic", (s) => [
				["first", () => s.pass(anthropic)],
				["seed", async () => s.seedServedMarkers()],
				["defer", () => s.pass(anthropic)],
				["defer again", () => s.pass(anthropic)],
				["bust", () => s.pass(anthropic, 90)],
				["defer after bust", () => s.pass(anthropic)],
			]);
			// Drops removed on a removing model, then Anthropic's own API.
			await run("removed-then-anthropic", (s) => [
				["first", () => s.pass(codex)],
				["queue", async () => s.queueOldest()],
				["bust", () => s.pass(codex, 90)],
				["anthropic", () => s.pass(anthropic)],
				["anthropic again", () => s.pass(anthropic)],
				["codex again", () => s.pass(codex)],
			]);
			// The store of a session that served the marker, with removal records
			// that cannot be read: the calls keep the marker.
			await run("unreadable-records", (s) => [
				["first", () => s.pass(router)],
				[
					"seed",
					async () => {
						s.seedServedMarkers();
						updateReplayDocument(
							s.db,
							`bytes-${shape}-unreadable-records`,
							(doc) => {
								(doc.piNative as Record<string, unknown>).toolInputs =
									"malformed";
								return true;
							},
						);
					},
				],
				["defer", () => s.pass(router)],
				["defer again", () => s.pass(router)],
				["bust", () => s.pass(router, 90)],
				["defer after bust", () => s.pass(router)],
			]);
			// `/ctx-flush` on a model that keeps the pair: the queued drops become
			// `full` rows without a removal record, sent with their arguments and
			// stored as kept on the first pass that may rebuild (the flush's own).
			await run("flush-keep-arcs", (s) => [
				["first", () => s.pass(router)],
				["queue", async () => s.queueOldest()],
				["flush", () => s.flush()],
				["defer", () => s.pass(router)],
				["defer again", () => s.pass(router)],
				["bust", () => s.pass(router, 90)],
				["defer after bust", () => s.pass(router)],
			]);
		}
	}
	__setPiHarnessKindForTesting(undefined);
	return out;
}

// ---------------------------------------------------------------------------
// Corpus 2: sessions without a kept dropped call, across pass kinds: first
// render, defer, an Oh My Pi side turn, /ctx-flush, execute reclaim, HARD
// folds by model and by system prompt, a fallback to the saved request, an
// emergency pass over active calls only, compaction off, a subagent, and a
// large replay document.

const codexA = {
	id: "codex-a",
	api: "openai-codex-responses",
	provider: "openai-codex",
	contextWindow: 100_000,
	maxTokens: 4096,
};
const codexB = { ...codexA, id: "codex-b" };

function unaffectedCalls(
	count: number,
	native: boolean,
	largeOld = 4,
): Message[] {
	const messages: Message[] = [userMessage("start", 1) as Message];
	for (let i = 0; i < count; i++) {
		const id = `call-${i}|fc-${i}`;
		// The oldest calls are large, so a drop removes them.
		const text =
			i < largeOld
				? `const big_${i} = "${"x".repeat(3200)}";`
				: `const small_${i} = ${i};`;
		const custom = i % 2 === 1;
		const args = custom ? { input: text } : { code: text };
		const item = custom
			? {
					type: "custom_tool_call",
					id: `fc-${i}`,
					call_id: `call-${i}`,
					name: "codemode",
					input: text,
				}
			: {
					type: "function_call",
					id: `fc-${i}`,
					call_id: `call-${i}`,
					name: "codemode",
					arguments: JSON.stringify(args),
				};
		messages.push(
			assistantMessage(`step ${i}`, 2 + i * 2, {
				api: codexA.api,
				provider: codexA.provider,
				model: codexA.id,
				content: [
					{ type: "text", text: `step ${i}` },
					{ type: "toolCall", id, name: "codemode", arguments: args },
				],
				...(native
					? {
							providerPayload: {
								type: "openaiResponsesHistory",
								provider: codexA.provider,
								dt: true,
								items: [item],
							},
						}
					: {}),
			}) as Message,
			toolResultMessage(id, `output-${i} `.repeat(300), 3 + i * 2) as Message,
		);
	}
	messages.push(userMessage("continue", 500) as Message);
	return messages;
}

type Ctx = ReturnType<typeof fakeContext>;
function contextFor(
	sessionId: string,
	messages: Message[],
	model: Record<string, unknown>,
	percent: number,
	systemPrompt: string,
	entryPrefix: string,
	chainBranch: boolean,
): Ctx {
	const ctx = fakeContext(
		sessionId,
		process.cwd(),
		messages.map((m, index) => `${entryPrefix}-${m.timestamp}-${index}`),
		messages as never,
	);
	if (chainBranch) {
		const branch = ctx.sessionManager.getBranch().map((entry, index, all) => ({
			...entry,
			parentId: all[index - 1]?.id ?? null,
		}));
		Object.assign(ctx.sessionManager, {
			getBranch: () => branch,
			getEntry: (id: string) => branch.find((entry) => entry.id === id),
		});
	}
	Object.assign(ctx, {
		model,
		getSystemPrompt: () => systemPrompt,
		getContextUsage: () => ({
			percent,
			tokens: percent * 1000,
			contextWindow: 100_000,
		}),
	});
	return ctx;
}

async function unaffectedShape(omp: boolean, native: boolean): Promise<Passes> {
	_resetHarnessForTesting();
	const db = createTestDb();
	if (omp) {
		_resetHarnessForTesting();
		setHarness("omp");
		__setPiHarnessKindForTesting("omp");
	}
	const sessionId = `unaffected-${omp ? "omp" : "pi"}-${native ? "native" : "plain"}`;
	const shape = `${omp ? "omp" : "pi"}${native ? "+native" : ""}`;
	const out: Passes = {};
	const fake = createFakePi();
	Object.assign(fake.pi, { getAllTools: () => [] });
	let systemPrompt = "system prompt v1";
	let failOnce: Error | undefined;
	const restore = __test.setPipelineResultObserverForTests((id) => {
		if (id === sessionId && failOnce) {
			const error = failOnce;
			failOnce = undefined;
			throw error;
		}
	});
	const register = (pi: unknown, options: Record<string, unknown>) =>
		registerPiContextHandler(
			pi as never,
			{
				db,
				injection: { injectionBudgetTokens: 10_000 },
				scheduler: { executeThresholdPercentage: 80 },
				heuristics: { clearReasoningAge: 100 },
				...options,
			} as never,
		);
	register(fake.pi, { protectedTags: 2 });
	registerCtxFlushCommand(fake.pi as never, { db });
	const handlerOf = (pi: { handlers: Map<string, unknown> }) =>
		pi.handlers.get("context") as (
			event: unknown,
			ctx: unknown,
		) => Promise<{ messages: Message[] }>;
	const base = unaffectedCalls(25, native, 4);
	const pass = async (
		label: string,
		percent: number,
		messages: Message[],
		model: Record<string, unknown> = codexA,
	) => {
		updateSessionMeta(db, sessionId, {
			lastResponseTime: 1_800_000_000_000,
			cacheTtl: "59m",
			lastContextPercentage: percent,
			lastInputTokens: percent * 1000,
		});
		const fresh = structuredClone(messages);
		const result = await handlerOf(fake)(
			{ messages: fresh },
			contextFor(sessionId, fresh, model, percent, systemPrompt, "entry", true),
		);
		await new Promise<void>((resolve) => setImmediate(resolve));
		out[`unaffected|${shape}|main|${label}`] = result.messages;
	};
	try {
		await pass("1 first render", 0, base);
		await pass("2 defer", 0, base);
		await pass("3 defer again", 0, base);
		if (omp) {
			await pass("4 side turn", 0, [
				...base,
				{
					role: "developer",
					attribution: "agent",
					timestamp: 900,
					content:
						"<system-reminder>\nEphemeral side-channel turn; reuses current conversation context.\nTool catalog attached only to keep prompt cache warm; tools NOT available this turn.\nDo NOT emit tool calls; reply plain text only. Tool calls discarded without execution.\n</system-reminder>",
				},
				{ ...(userMessage("side q", 901) as Message), attribution: "agent" },
			]);
			// 0.49.95 gave the side question the session's next number and stored it.
			// It goes out without one now. With that number put back, the request
			// has to be the recorded one, so nothing else in it may have changed.
			const key = `unaffected|${shape}|main|4 side turn`;
			const question = out[key].at(-1) as Message;
			expect(question.content).toBe("side q");
			const newest = Math.max(
				...getTagsBySession(db, sessionId).map((tag) => tag.tagNumber),
			);
			out[key] = [
				...out[key].slice(0, -1),
				{ ...question, content: `§${newest + 1}§ side q` },
			];
		}
		// Drops of large calls outside the newest calls are removed (`full`).
		const tools = getTagsBySession(db, sessionId)
			.filter((tag) => tag.type === "tool")
			.sort((a, b) => a.tagNumber - b.tagNumber);
		queuePendingOp(db, sessionId, tools[0].tagNumber, "drop");
		await (
			fake.commands.get("ctx-flush") as {
				handler: (args: string, ctx: unknown) => Promise<void>;
			}
		).handler("", fakeContext(sessionId));
		await pass("5 after /ctx-flush", 0, base);
		await pass("6 defer after flush", 0, base);
		queuePendingOp(db, sessionId, tools[1].tagNumber, "drop");
		queuePendingOp(db, sessionId, tools[2].tagNumber, "drop");
		await pass("7 execute reclaim", 81, base);
		await pass("8 HARD fold by model", 0, base, codexB);
		systemPrompt = "system prompt v2";
		await pass("9 HARD fold by system prompt", 0, base, codexB);
		failOnce = new Error("simulated failure after the pipeline");
		await pass(
			"10 fallback to the saved request",
			0,
			[...base, userMessage("tail", 600) as Message],
			codexB,
		);
		const kept = getTagsBySession(db, sessionId).filter(
			(tag) =>
				tag.type === "tool" &&
				tag.status === "dropped" &&
				tag.dropMode !== "full",
		);
		expect(kept).toHaveLength(0);

		// Active calls only, under emergency pressure.
		const activeId = `${sessionId}-active`;
		const fakeActive = createFakePi();
		Object.assign(fakeActive.pi, { getAllTools: () => [] });
		register(fakeActive.pi, { protectedTags: 100 });
		const active = async (label: string, percent: number) => {
			updateSessionMeta(db, activeId, {
				lastResponseTime: 1_800_000_000_000,
				cacheTtl: "59m",
				lastContextPercentage: percent,
				lastInputTokens: percent * 1000,
			});
			const fresh = structuredClone(base.slice(0, 12));
			const result = await handlerOf(fakeActive)(
				{ messages: fresh },
				contextFor(activeId, fresh, codexA, percent, "sys", "entry-a", true),
			);
			await new Promise<void>((resolve) => setImmediate(resolve));
			out[`unaffected|${shape}|active-only|${label}`] = result.messages;
		};
		await active("11 first", 0);
		await active("12 emergency at 90%", 90);
		await active("13 defer after emergency", 0);
		expect(
			getTagsBySession(db, activeId).filter((tag) => tag.status === "dropped"),
		).toHaveLength(0);
		clearContextHandlerSession(activeId);

		// Compaction off.
		const offId = `${sessionId}-off`;
		const fakeOff = createFakePi();
		Object.assign(fakeOff.pi, { getAllTools: () => [] });
		registerPiContextHandler(
			fakeOff.pi as never,
			{
				db,
				compactionOff: true,
				injection: { injectionBudgetTokens: 10_000 },
			} as never,
		);
		{
			const fresh = structuredClone(base.slice(0, 6));
			const ctx = contextFor(
				offId,
				fresh,
				codexA,
				0,
				"sys",
				"entry-off",
				false,
			);
			await handlerOf(fakeOff)({ messages: structuredClone(fresh) }, ctx);
			const result = await handlerOf(fakeOff)({ messages: fresh }, ctx);
			out[`unaffected|${shape}|compaction-off|14 steady`] = result.messages;
		}
		clearContextHandlerSession(offId);

		// A subagent whose drops are removed.
		const subId = `${sessionId}-subagent`;
		const subMessages = unaffectedCalls(6, native, 6);
		const fakeSub = createFakePi();
		Object.assign(fakeSub.pi, { getAllTools: () => [] });
		registerPiContextHandler(
			fakeSub.pi as never,
			{
				db,
				protectedTags: 1,
				scheduler: { executeThresholdPercentage: 80 },
				heuristics: { clearReasoningAge: 100 },
			} as never,
		);
		const sub = async (label: string, percent: number) => {
			updateSessionMeta(db, subId, {
				isSubagent: true,
				lastResponseTime: 1_800_000_000_000,
				cacheTtl: "59m",
				lastContextPercentage: percent,
				lastInputTokens: percent * 1000,
			});
			const fresh = structuredClone(subMessages);
			const result = await handlerOf(fakeSub)(
				{ messages: fresh },
				contextFor(subId, fresh, codexA, percent, "sys", "entry-sub", false),
			);
			await new Promise<void>((resolve) => setImmediate(resolve));
			out[`unaffected|${shape}|subagent|${label}`] = result.messages;
		};
		await sub("15 first", 0);
		const subTools = getTagsBySession(db, subId)
			.filter((tag) => tag.type === "tool")
			.sort((a, b) => a.tagNumber - b.tagNumber);
		queuePendingOp(db, subId, subTools[0].tagNumber, "drop");
		await sub("16 defer", 0);
		await sub("17 execute", 81);
		await sub("18 defer after", 0);
		clearContextHandlerSession(subId);

		// A long session's replay document: many served numbers and inputs.
		publishPiServedNumbers(
			db,
			sessionId,
			Array.from({ length: 500 }, (_, i) => i + 1),
		);
		saveNativeToolInputs(
			db,
			sessionId,
			new Map(
				Array.from({ length: 100 }, (_, i) => [
					`hist-call-${i}`,
					JSON.stringify({ path: `src/module-${i}.ts`, line: i }),
				]),
			),
		);
		await pass("19 defer with a large replay document", 0, base, codexB);
		return out;
	} finally {
		restore();
		clearContextHandlerSession(sessionId);
		resetLkgSlotsForTest();
		db.close();
		__setPiHarnessKindForTesting(undefined);
		_resetHarnessForTesting();
	}
}

async function unaffectedCorpus(): Promise<Passes> {
	return {
		...(await unaffectedShape(false, false)),
		...(await unaffectedShape(false, true)),
		...(await unaffectedShape(true, false)),
		...(await unaffectedShape(true, true)),
	};
}

// ---------------------------------------------------------------------------
// The passes whose request differs from 0.49.95, and why.

const CHANGED_PASSES: Array<{
	match: (key: string) => boolean;
	why: string;
	/** Calls of the pass expected to keep the marker (by call id). */
	keepsMarker?: (call: string) => boolean;
}> = [
	{
		// A dropped call removed on a model that allows it, now on a model that
		// keeps the pair (the router): sent with its arguments instead of the
		// marker, from the first pass on that model.
		match: (key) =>
			/^kept-call\|[^|]+\|removed-then-keep-arcs\|(router|router again)$/.test(
				key,
			),
		why: "a kept call with a recorded removal is sent with its arguments",
	},
	{
		// The same, for a session that already served the marker: the request
		// changes on its next pass of any kind, once, and stays.
		match: (key) => /^kept-call\|[^|]+\|serving-markers\|(?!first$)/.test(key),
		why: "a session that served the marker sends the arguments from its next pass",
	},
	{
		// A call a pass keeps in place no longer gets a removal record: a new
		// drop kept as a skeleton, or an active call measured for an emergency
		// drop. Its native item keeps the input the host gave it.
		match: (key) =>
			/^kept-call\|(pi|omp)\+native\|(removing-model\|(bust|defer after bust)|keep-arcs-model\|(bust|defer after bust|anthropic|anthropic bust)|removed-then-(keep-arcs|anthropic)\|(bust|codex again))$/.test(
				key,
			),
		why: "a call kept in place gets no removal record",
	},
	{
		// `/ctx-flush` on a model that keeps the pair. 0.49.95 and 0.49.97
		// sent the six flushed calls, `full` rows without a removal record,
		// with the marker in both copies on every pass; they now carry the
		// arguments the model wrote. On the native shapes the bust passes also
		// change as above: a call kept in place gets no removal record.
		match: (key) =>
			/^kept-call\|(pi|omp)(\+native)?\|flush-keep-arcs\|(defer|defer again|bust|defer after bust)$/.test(
				key,
			),
		why: "flushed calls kept in place are sent with their arguments",
	},
	{
		// On Anthropic's own API the dropped calls keep the marker in both
		// copies, as in 0.49.95; only other calls kept in place change, as
		// above. Ten calls were dropped on the removing model here.
		match: (key) =>
			/^kept-call\|(pi|omp)\+native\|removed-then-anthropic\|(anthropic|anthropic again)$/.test(
				key,
			),
		why: "Anthropic's own API keeps the marker; a call kept in place gets no removal record",
		keepsMarker: (call) => /^call-[0-9]$/.test(call),
	},
	{
		// The same for the six calls seeded as served with the marker.
		match: (key) =>
			/^kept-call\|(pi|omp)\+native\|serving-markers-anthropic\|(bust|defer after bust)$/.test(
				key,
			),
		why: "Anthropic's own API keeps the marker; a call kept in place gets no removal record",
		keepsMarker: (call) => /^call-[0-5]$/.test(call),
	},
	{
		// The same for active calls under emergency pressure with nothing
		// dropped: measuring them no longer records their removal.
		match: (key) =>
			/^unaffected\|(pi|omp)\+native\|active-only\|(12 emergency at 90%|13 defer after emergency)$/.test(
				key,
			),
		why: "measuring an active call does not record its removal",
	},
];

type Digest = { bytes: string; shape: string };
const digestAll = (passes: Passes): Record<string, Digest> =>
	Object.fromEntries(
		Object.entries(passes)
			.sort(([a], [b]) => a.localeCompare(b))
			.map(([key, messages]) => [
				key,
				{ bytes: sha(messages), shape: sha(shapeOf(messages)) },
			]),
	);

describe("requests compared with 0.49.95, pass by pass", () => {
	it("are identical except in the arguments of kept calls, on the listed passes", async () => {
		const passes = {
			...(await keptCallCorpus()),
			...(await unaffectedCorpus()),
		};
		const observed = digestAll(passes);
		const recordTo = process.env.MC_RECORD_KEPT_CALL_BASELINE;
		if (recordTo) {
			writeFileSync(recordTo, `${JSON.stringify(observed, null, "\t")}\n`);
			return;
		}
		const baseline = JSON.parse(readFileSync(BASELINE, "utf8")) as Record<
			string,
			Digest
		>;
		expect(Object.keys(observed)).toEqual(Object.keys(baseline));
		const problems: string[] = [];
		let identical = 0;
		let changed = 0;
		for (const [key, digest] of Object.entries(observed)) {
			const recorded = baseline[key];
			const expected = CHANGED_PASSES.find((entry) => entry.match(key));
			if (!expected) {
				if (digest.bytes === recorded.bytes) identical++;
				else problems.push(`${key}: differs from 0.49.95`);
				continue;
			}
			changed++;
			if (digest.shape !== recorded.shape)
				problems.push(
					`${key}: differs outside tool arguments (${expected.why})`,
				);
			if (digest.bytes === recorded.bytes)
				problems.push(
					`${key}: listed as changed but identical (${expected.why})`,
				);
			for (const call of nonRealArguments(passes[key]))
				if (!expected.keepsMarker?.(call.split(/[|:]/)[0]))
					problems.push(`${key}: ${call}`);
		}
		expect(problems).toEqual([]);
		expect({ identical, changed }).toEqual({ identical: 162, changed: 72 });
	});
});
