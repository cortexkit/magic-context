// A change to bytes already sent that was saved without a served request
// carrying it (a /ctx-flush before a restart, or a rebuilding pass refused
// after its pipeline saved the change) must never be replayed in front of
// signed thinking produced before it. The saved-change record
// (storage-unserved-rewrite.ts) makes the next main pass a rebuild: it removes
// the kept signed thinking, reports the rewrite, and the request after it is a
// plain cache hit.
//
// Oracle: the reply carrying SIGNED REASONING was produced after `birth`, the
// request served just before it. Any later request that still carries that
// thinking must serve exactly `birth`'s provider-visible messages in front of
// the reply (thinking parts aside). A request that changes them and keeps the
// thinking is what Anthropic rejects on a prefix-bound model.
import { afterEach, describe, expect, spyOn, test } from "bun:test";
import { appendCompartments } from "@magic-context/core/features/magic-context/compartment-storage";
import { insertMemory } from "@magic-context/core/features/magic-context/memory";
import { resolveProjectIdentity } from "@magic-context/core/features/magic-context/memory/project-identity";
import {
	appendM0Mutation,
	getTagsBySession,
	insertTag,
	queuePendingOp,
	updateTagStatus,
} from "@magic-context/core/features/magic-context/storage";
import { bumpProjectMemoryEpoch } from "@magic-context/core/features/magic-context/storage-project-state";
import { updateReplayDocument } from "@magic-context/core/features/magic-context/storage-replay-document";
import { readSessionMetaCollection } from "@magic-context/core/features/magic-context/storage-session-collections";
import * as savedChangeRecord from "@magic-context/core/features/magic-context/storage-unserved-rewrite";
import { dropSlot } from "@magic-context/core/hooks/magic-context/lkg-slot";
import * as logger from "@magic-context/core/shared/logger";
import {
	fixture,
	type Message,
	opus,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import { __test, signalPiHistoryRefresh } from "./context-handler";
import { stripPiThinkingUnrecorded } from "./provider-error-recovery-pi";
import { assistantMessage, heavyReasoningUsage } from "./test-utils.test";

afterEach(runCleanups);

const { readUnservedRewrite, raiseRewriteEpoch } = savedChangeRecord;
const SIGNED = "SIGNED REASONING";
let clock = Date.now() - 1_000_000;
const t = () => clock++;

const user = (text: string): Message => ({
	role: "user",
	timestamp: t(),
	content: [{ type: "text", text }],
});
const signedReply = (): Message =>
	assistantMessage("answer", t(), {
		api: opus.api,
		provider: opus.provider,
		model: opus.id,
		usage: heavyReasoningUsage(),
		content: [
			{ type: "thinking", thinking: SIGNED, thinkingSignature: "sig-probe" },
			{ type: "text", text: "answer" },
		],
	}) as Message;
const plainAssistant = (text: string): Message =>
	assistantMessage(text, t(), {
		api: opus.api,
		provider: opus.provider,
		model: opus.id,
	}) as Message;
function toolArc(
	id: string,
	name: string,
	args: Record<string, unknown>,
	output: string,
): Message[] {
	const call = assistantMessage("", t(), {
		api: opus.api,
		provider: opus.provider,
		model: opus.id,
		stopReason: "toolUse",
		content: [{ type: "toolCall", id, name, arguments: args }],
	}) as Message;
	const result: Message = {
		role: "toolResult",
		toolCallId: id,
		toolName: name,
		content: [{ type: "text", text: output }],
		isError: false,
		timestamp: t(),
	};
	return [call, result];
}

type Part = Record<string, unknown>;
const visiblePart = (part: Part): string | null => {
	if (part.type === "thinking" || part.type === "redacted_thinking")
		return null;
	if (part.type === "text") return `text:${String(part.text)}`;
	if (part.type === "toolCall")
		return `call:${String(part.id)}:${String(part.name)}:${JSON.stringify(part.arguments)}`;
	if (part.type === "image")
		return `image:${String(part.mimeType)}:${String(part.data).length}`;
	return JSON.stringify(part);
};
const visible = (message: Message): string => {
	const content = message.content;
	const parts =
		typeof content === "string"
			? [`text:${content}`]
			: Array.isArray(content)
				? (content as Part[]).flatMap((part) => {
						const v = visiblePart(part);
						return v === null ? [] : [v];
					})
				: [];
	return JSON.stringify({
		role: message.role,
		toolCallId: message.toolCallId,
		parts,
	});
};
const hasSigned = (message: Message) =>
	message.role === "assistant" &&
	Array.isArray(message.content) &&
	(message.content as Part[]).some(
		(part) => part.type === "thinking" && part.thinking === SIGNED,
	);

/** Null when the request is valid for the signed block; else what changed. */
function bindingProblem(birth: Message[], now: Message[]): string | null {
	const index = now.findIndex(hasSigned);
	if (index < 0) return null;
	const before = now.slice(0, index).map(visible);
	const born = birth.map(visible);
	if (before.length !== born.length)
		return `prefix has ${before.length} messages, birth had ${born.length}`;
	for (let i = 0; i < born.length; i++)
		if (before[i] !== born[i])
			return `message ${i} changed: ${born[i]?.slice(0, 120)} -> ${before[i]?.slice(0, 120)}`;
	return null;
}

type Fixture = ReturnType<typeof fixture>;
/**
 * `refused-at-head`: the pass is refused right after it wrote a new history
 * head and before it reached its rebuild permission, so only the head's own
 * raise records the change.
 */
type Mode = "control" | "refused" | "lkg" | "restart" | "refused-at-head";
interface Lane {
	name: string;
	prefix: () => Message[];
	options?: Record<string, unknown>;
	omp?: boolean;
	/** Runs after the warm pass and before the executing pass. */
	prepare?: (f: Fixture, session: string) => Promise<void>;
	executingPercent?: number;
	/** Messages after the prefix; default: the signed reply, then a new user turn. */
	tail?: () => Message[];
	/** The lane saves a change to served bytes before the executing pass serves it. */
	saves?: boolean;
	/** The control pass changes bytes without reporting a rewrite (a reporting gap this file does not cover). */
	controlUnreported?: boolean;
	/** The lane drops messages or tool outputs: every stored drop must be rendered. */
	drops?: boolean;
}

interface Served {
	label: string;
	messages: Message[];
	/** The pipeline's rewrite report, or undefined when no pipeline ran (a replay). */
	bust: boolean | undefined;
}

/** One pass; the pipeline's report is read only when this pass produced one. */
async function serve(
	f: Fixture,
	label: string,
	percent: number,
	input: Message[],
): Promise<Served> {
	const before = f.results.length;
	const messages = await f.pass(percent, input);
	const bust =
		f.results.length > before
			? (f.results.at(-1) as { bustedThisPass?: boolean }).bustedThisPass
			: undefined;
	return { label, messages, bust };
}

const textOf = (message: Message): string =>
	typeof message.content === "string"
		? message.content
		: Array.isArray(message.content)
			? (message.content as Part[])
					.map((part) => (part.type === "text" ? String(part.text) : ""))
					.join("\n")
			: "";

/**
 * Every tag the store holds as dropped is rendered as dropped in `messages`: a
 * dropped message part is sent as its placeholder, never its text, and a
 * dropped tool output is sent as its placeholder or not at all.
 */
function dropRenderProblems(
	f: Fixture,
	session: string,
	messages: Message[],
	checked: { drops: number },
): string[] {
	const problems: string[] = [];
	for (const tag of getTagsBySession(f.db, session)) {
		if (tag.status !== "dropped") continue;
		checked.drops++;
		const placeholder = `[dropped §${tag.tagNumber}§]`;
		if (tag.type === "tool") {
			const result = messages.find(
				(message) => message.toolCallId === tag.messageId,
			);
			if (result && textOf(result).trim() !== placeholder)
				problems.push(
					`tool tag ${tag.tagNumber} is dropped in the store but its output is sent: ${textOf(result).slice(0, 60)}`,
				);
			continue;
		}
		const timestamp = Number(/^entry-(\d+)/.exec(tag.messageId)?.[1]);
		const message = messages.find((row) => row.timestamp === timestamp);
		if (!message) continue;
		const text = textOf(message);
		if (!text.includes(placeholder))
			problems.push(
				`message tag ${tag.tagNumber} is dropped in the store but sent as: ${text.slice(0, 60)}`,
			);
	}
	return problems;
}

const owed = (f: Fixture, session: string) =>
	readUnservedRewrite(f.db, session).owed;
const counters = (f: Fixture, session: string) => {
	const state = readUnservedRewrite(f.db, session);
	return { rewriteEpoch: state.rewriteEpoch, servedEpoch: state.servedEpoch };
};

/**
 * The first served request whose provider-visible bytes differ from the
 * request served before the event must report the rewrite, and the request
 * after it must be a plain cache hit: the same bytes, no rewrite reported.
 */
function rewriteThenCacheHit(warm: Message[], served: Served[]): string[] {
	const problems: string[] = [];
	const warmVisible = JSON.stringify(warm.map(visible));
	const index = served.findIndex(
		(request) => JSON.stringify(request.messages.map(visible)) !== warmVisible,
	);
	if (index < 0) return problems;
	const changed = served[index] as Served;
	if (changed.bust !== true)
		problems.push(
			`${changed.label}: changed bytes without reporting a rewrite`,
		);
	const next = served[index + 1];
	if (next) {
		if (JSON.stringify(next.messages) !== JSON.stringify(changed.messages))
			problems.push(`${next.label}: not the same bytes as ${changed.label}`);
		if (next.bust !== false)
			problems.push(`${next.label}: reported a rewrite after the rewrite`);
	}
	return problems;
}

async function run(lane: Lane, mode: Mode) {
	const session = `unserved-${lane.name}-${mode}`;
	const prefix = lane.prefix();
	const full = [
		...prefix,
		...(lane.tail ? lane.tail() : [signedReply(), user("LATEST")]),
	];
	const f = fixture(session, full, opus, lane.options ?? {}, lane.omp ?? false);
	const problems: string[] = [];
	// The reply is produced after this request.
	const birth = await f.pass(0, prefix);
	const warm = await f.pass(0, full);
	const warmProblem = bindingProblem(birth, warm);
	if (warmProblem) problems.push(`warm: ${warmProblem}`);
	await lane.prepare?.(f, session);
	const beforeEvent = counters(f, session);
	if (mode === "restart") f.restart();
	if (mode === "refused" || mode === "refused-at-head")
		dropSlot(session, "test-force-refusal");
	if (mode === "refused" || mode === "lkg") f.failNextAfterPipeline();
	const headRefusal =
		mode === "refused-at-head"
			? spyOn(savedChangeRecord, "peekHeadWriteRaise").mockImplementationOnce(
					() => {
						throw new Error(
							"refused after the head write, before the permission",
						);
					},
				)
			: undefined;
	const served: Served[] = [];
	let refused = false;
	try {
		const attempted = mode === "refused-at-head" ? structuredClone(full) : full;
		if (mode === "refused-at-head") {
			// With signed thinking present, the head and its omission commit or
			// roll back together. Witness the independently committed head write,
			// then retry from the original history that still has the signatures.
			stripPiThinkingUnrecorded(attempted, opus.provider, opus.id);
		}
		served.push(
			await serve(f, "executing", lane.executingPercent ?? 90, attempted),
		);
	} catch {
		refused = true;
	} finally {
		headRefusal?.mockRestore();
	}
	const afterExecuting = counters(f, session);
	const owedAfterExecuting = owed(f, session);
	// Each request is checked against the drops the store holds right after it.
	const checked = { drops: 0 };
	const checkDrops = (request: Served) => {
		if (!lane.drops) return;
		for (const problem of dropRenderProblems(
			f,
			session,
			request.messages,
			checked,
		))
			problems.push(`${request.label}: ${problem}`);
	};
	for (const request of served) checkDrops(request);
	for (let i = 1; i <= 2; i++) {
		const next = await serve(f, `next ${i}`, 0, full);
		served.push(next);
		checkDrops(next);
	}
	for (const request of served) {
		const problem = bindingProblem(birth, request.messages);
		if (problem) problems.push(`${request.label}: ${problem}`);
	}
	problems.push(
		...rewriteThenCacheHit(warm, served).filter(
			(problem) =>
				!(
					mode === "control" &&
					lane.controlUnreported &&
					problem.endsWith("changed bytes without reporting a rewrite")
				),
		),
	);
	if (owed(f, session)) problems.push("a release is still owed at the end");
	const warmVisible = JSON.stringify(warm.map(visible));
	return {
		/** How many stored drops the served requests were checked against. */
		dropsChecked: checked.drops,
		/** Some served request changed bytes in front of the reply: the lane acted. */
		reached: served.some(
			(request) =>
				JSON.stringify(request.messages.map(visible)) !== warmVisible,
		),
		problems,
		refused,
		beforeEvent,
		afterExecuting,
		owedAfterExecuting,
	};
}

function messageTag(f: Fixture, session: string, timestamp: number): number {
	const tag = getTagsBySession(f.db, session).find(
		(row) =>
			row.type === "message" && row.messageId.startsWith(`entry-${timestamp}`),
	);
	if (!tag) throw new Error(`missing tag for entry-${timestamp}`);
	return tag.tagNumber;
}

const BULK = "ROW value = compute(input, options); // generated line\n";

function dropLane(name: string, flush: boolean, omp = false): Lane {
	let target = 0;
	return {
		name,
		omp,
		saves: true,
		drops: true,
		prefix: () => {
			const first = user("PLAIN DROP SOURCE");
			target = first.timestamp as number;
			return [first];
		},
		prepare: async (f, session) => {
			queuePendingOp(f.db, session, messageTag(f, session, target), "drop");
			if (flush) await f.flush();
		},
	};
}

/** The signed step is still open: a tool call whose result ends the request. */
function openTurnTail(): Message[] {
	const step = signedReply();
	step.stopReason = "toolUse";
	step.content = [
		{ type: "thinking", thinking: SIGNED, thinkingSignature: "sig-probe" },
		{
			type: "toolCall",
			id: "open-1",
			name: "bash",
			arguments: { command: "ls" },
		},
	];
	return [
		step,
		{
			role: "toolResult",
			toolCallId: "open-1",
			toolName: "bash",
			content: [{ type: "text", text: "a.ts" }],
			isError: false,
			timestamp: t(),
		},
	];
}

const lanes: Lane[] = [
	{ ...dropLane("flushed-drop-open-turn", true), tail: openTurnTail },
	dropLane("flushed-drop", true),
	dropLane("flushed-drop-omp", true, true),
	dropLane("queued-drop", false),
	{
		name: "emergency-tool-drop",
		saves: true,
		drops: true,
		options: { protectedTags: 2, heuristics: {} },
		executingPercent: 92,
		prefix: () => [
			user("run the big commands"),
			...toolArc("big-1", "bash", { command: "seq 1" }, BULK.repeat(700)),
			...toolArc("big-2", "bash", { command: "seq 2" }, BULK.repeat(700)),
			...toolArc("big-3", "bash", { command: "seq 3" }, BULK.repeat(700)),
			plainAssistant("done"),
			user("continue"),
		],
	},
	{
		name: "memory-fold",
		saves: true,
		options: {
			injection: { injectionBudgetTokens: 10_000, memoryEnabled: true },
		},
		prefix: () => [user("start the task")],
		prepare: async (f, sessionId) => {
			const project = resolveProjectIdentity(process.cwd());
			insertMemory(f.db, {
				projectPath: project,
				category: "USER_DIRECTIVES",
				content: "Always use Bun for scripts",
			} as never);
			bumpProjectMemoryEpoch(f.db, project);
			appendM0Mutation(f.db, {
				sessionId,
				mutationType: "recomp_boundary_change",
				targetId: null,
				queuedAt: Date.now(),
			});
		},
	},
];

describe("a saved change no served request carried (Pi, Oh My Pi)", () => {
	for (const lane of lanes)
		for (const mode of ["control", "refused", "lkg", "restart"] as Mode[])
			test(`${lane.name} ${mode}: no kept thinking behind the change; the rewrite is reported once`, async () => {
				const result = await run(lane, mode);
				expect(result.problems).toEqual([]);
				// The drop assertion is not vacuous: the store held drops to check
				// (a restart before a queued drop is drained drops nothing).
				if (lane.drops && mode !== "restart")
					expect(result.dropsChecked).toBeGreaterThan(0);
				if (lane.saves && (mode === "refused" || mode === "lkg")) {
					// A refused pass leaves the debt and records nothing as served;
					// a replay of the last good request changes neither number.
					expect(result.owedAfterExecuting).toBe(true);
					expect(result.afterExecuting.servedEpoch).toBe(
						result.beforeEvent.servedEpoch,
					);
				}
			}, 30_000);
});

/** A completed signed turn after one user message, as the lanes above use. */
function signedSession(name: string, omp = false) {
	const first = user("PLAIN DROP SOURCE");
	const prefix = [first];
	const full = [...prefix, signedReply(), user("LATEST")];
	const session = `unserved-${name}`;
	const f = fixture(session, full, opus, {}, omp);
	return {
		f,
		session,
		prefix,
		full,
		dropFirst: () =>
			queuePendingOp(
				f.db,
				session,
				messageTag(f, session, first.timestamp as number),
				"drop",
			),
	};
}

describe("who raises and who records the saved-change counter (Pi)", () => {
	test("/ctx-flush raises the counter when it saves a drop, and an empty flush raises nothing", async () => {
		const s = signedSession("flush-raises");
		await s.f.pass(0, s.prefix);
		await s.f.pass(0, s.full);
		const before = counters(s.f, s.session);
		expect(owed(s.f, s.session)).toBe(false);
		s.dropFirst();
		await s.f.flush();
		expect(counters(s.f, s.session).rewriteEpoch).toBe(before.rewriteEpoch + 1);
		expect(owed(s.f, s.session)).toBe(true);
		await s.f.flush();
		expect(counters(s.f, s.session).rewriteEpoch).toBe(before.rewriteEpoch + 1);
	});

	test("a change saved by another writer while the pass runs stays owed after the pass is served", async () => {
		const s = signedSession("concurrent-raise");
		const birth = await s.f.pass(0, s.prefix);
		await s.f.pass(0, s.full);
		s.dropFirst();
		await s.f.flush();
		const entry = counters(s.f, s.session);
		let raisedMidPass = false;
		const restore = __test.setMutationGateObserverForTests(() => {
			if (raisedMidPass) return;
			raisedMidPass = true;
			raiseRewriteEpoch(s.f.db, s.session);
		});
		let first: Served;
		try {
			first = await serve(s.f, "first", 0, s.full);
		} finally {
			restore();
		}
		expect(raisedMidPass).toBe(true);
		// The pass records the value it read at entry, never the later one.
		expect(counters(s.f, s.session)).toEqual({
			rewriteEpoch: entry.rewriteEpoch + 1,
			servedEpoch: entry.rewriteEpoch,
		});
		expect(owed(s.f, s.session)).toBe(true);
		const second = await serve(s.f, "second", 0, s.full);
		const third = await serve(s.f, "third", 0, s.full);
		for (const request of [first, second, third])
			expect(bindingProblem(birth, request.messages)).toBeNull();
		expect(second.bust).toBe(true);
		expect(third.bust).toBe(false);
		expect(JSON.stringify(third.messages)).toBe(
			JSON.stringify(second.messages),
		);
		expect(owed(s.f, s.session)).toBe(false);
	});

	test("a death between serving and the record costs one more rewrite, never a wrong request", async () => {
		const s = signedSession("death-before-record");
		const birth = await s.f.pass(0, s.prefix);
		await s.f.pass(0, s.full);
		s.dropFirst();
		await s.f.flush();
		const record = spyOn(
			savedChangeRecord,
			"recordServedRewriteEpoch",
		).mockImplementationOnce(() => {
			throw new Error("the process ended before the record was written");
		});
		let first: Served;
		try {
			first = await serve(s.f, "first", 0, s.full);
		} finally {
			record.mockRestore();
		}
		expect(owed(s.f, s.session)).toBe(true);
		const second = await serve(s.f, "second", 0, s.full);
		const third = await serve(s.f, "third", 0, s.full);
		for (const request of [first, second, third]) {
			expect(bindingProblem(birth, request.messages)).toBeNull();
			expect(request.messages.some(hasSigned)).toBe(false);
		}
		expect(first.bust).toBe(true);
		expect(second.bust).toBe(true);
		expect(third.bust).toBe(false);
		expect(owed(s.f, s.session)).toBe(false);
	});

	test("a counter that cannot be read is neither consulted nor written: the session behaves as before", async () => {
		const s = signedSession("unreadable-counter");
		await s.f.pass(0, s.prefix);
		const warm = await serve(s.f, "warm", 0, s.full);
		expect(warm.messages.some(hasSigned)).toBe(true);
		expect(
			updateReplayDocument(s.f.db, s.session, (doc) => {
				doc.version = 2;
				doc.rewriteEpoch = "not a number";
				return true;
			}),
		).toBe(true);
		const raw = () =>
			readSessionMetaCollection(s.f.db, s.session, "trailing_blank_decisions");
		const before = raw();
		const deferred = await serve(s.f, "defer", 0, s.full);
		expect(deferred.bust).toBe(false);
		expect(JSON.stringify(deferred.messages)).toBe(
			JSON.stringify(warm.messages),
		);
		// A rebuilding pass writes no counter to it either.
		s.dropFirst();
		await serve(s.f, "rebuild", 90, s.full);
		expect(raw()).toBe(before);
	});

	for (const refusedFirst of [false, true])
		test(`a flush under a signed-thinking hold, ${refusedFirst ? "the flush pass refused, " : ""}then a restart before any served request: the saved-change record makes the next pass the rebuild`, async () => {
			const first = user("PLAIN DROP SOURCE");
			const prefix = [first];
			const full = [...prefix, ...openTurnTail()];
			const session = `unserved-hold-restart-${refusedFirst}`;
			const f = fixture(session, full, opus, {});
			const birth = await f.pass(0, prefix);
			await f.pass(0, full);
			queuePendingOp(
				f.db,
				session,
				messageTag(f, session, first.timestamp as number),
				"drop",
			);
			await f.flush();
			if (refusedFirst) {
				// The flush pass is not held; it is refused after its pipeline, so
				// nothing it decided reaches the provider.
				dropSlot(session, "test-force-refusal");
				f.failNextAfterPipeline();
				await expect(f.pass(0, full)).rejects.toThrow();
			}
			expect(owed(f, session)).toBe(true);
			f.restart();
			const rebuilt = await serve(f, "rebuilt", 0, full);
			expect(bindingProblem(birth, rebuilt.messages)).toBeNull();
			expect(rebuilt.bust).toBe(true);
			expect(rebuilt.messages.some(hasSigned)).toBe(false);
			expect(JSON.stringify(rebuilt.messages)).toContain("[dropped §");
			const next = await serve(f, "next", 0, full);
			expect(next.bust).toBe(false);
			expect(JSON.stringify(next.messages)).toBe(
				JSON.stringify(rebuilt.messages),
			);
			expect(owed(f, session)).toBe(false);
		});

	test("an Oh My Pi side turn strips its own request, saves no removal and records nothing as served", async () => {
		const s = signedSession("side-turn", true);
		const birth = await s.f.pass(0, s.prefix);
		await s.f.pass(0, s.full);
		s.dropFirst();
		await s.f.flush();
		// After a restart only the saved record says the kept thinking must be
		// removed: the in-memory signal the flush set, which lets any pass
		// (a side turn too) rebuild today, is gone.
		s.f.restart();
		const strips = () =>
			readSessionMetaCollection(
				s.f.db,
				s.session,
				"merged_reasoning_stripped_ids",
			);
		const stripsBefore = strips();
		const countersBefore = counters(s.f, s.session);
		const side = await s.f.pass(0, [
			...s.full,
			{
				role: "developer",
				attribution: "agent",
				content:
					"<system-reminder>\nEphemeral side-channel turn; reuses current conversation context.\nTool catalog attached only to keep prompt cache warm; tools NOT available this turn.\nDo NOT emit tool calls; reply plain text only. Tool calls discarded without execution.\n</system-reminder>",
				timestamp: t(),
			} as unknown as Message,
			{ ...user("a quick side question"), attribution: "agent" } as Message,
		]);
		expect(side.some(hasSigned)).toBe(false);
		expect(strips()).toBe(stripsBefore);
		expect(counters(s.f, s.session).servedEpoch).toBe(
			countersBefore.servedEpoch,
		);
		expect(owed(s.f, s.session)).toBe(true);
		const main = await serve(s.f, "main", 0, s.full);
		expect(bindingProblem(birth, main.messages)).toBeNull();
		expect(main.bust).toBe(true);
		expect(owed(s.f, s.session)).toBe(false);
	});

	test("a session that never flushes and is never refused: defer passes keep the thinking and write no counter", async () => {
		const s = signedSession("plain");
		await s.f.pass(0, s.prefix);
		const warm = await serve(s.f, "warm", 0, s.full);
		expect(warm.messages.some(hasSigned)).toBe(true);
		const raw = () =>
			readSessionMetaCollection(s.f.db, s.session, "trailing_blank_decisions");
		const documentBefore = raw();
		expect(owed(s.f, s.session)).toBe(false);
		for (let i = 0; i < 2; i++) {
			const next = await serve(s.f, `defer ${i}`, 0, s.full);
			expect(next.bust).toBe(false);
			expect(next.messages.some(hasSigned)).toBe(true);
			expect(JSON.stringify(next.messages)).toBe(JSON.stringify(warm.messages));
		}
		expect(raw()).toBe(documentBefore);
		expect(owed(s.f, s.session)).toBe(false);
	});
});

/** Large outputs after the subject push it out of the protected window. */
const padding = (): Message[] => [
	...toolArc("pad-1", "bash", { command: "seq 8" }, BULK.repeat(700)),
	...toolArc("pad-2", "bash", { command: "seq 9" }, BULK.repeat(700)),
	plainAssistant("padded"),
	user("continue"),
];
/**
 * /ctx-flush with nothing queued: it saves nothing and only signals that the
 * next pass may rebuild, so the routine cleanup lanes run on that pass.
 */
const flushRide = async (f: Fixture) => {
	await f.flush();
};

/**
 * More lanes that save a change: heuristic dedup, an m[1] refresh and a cut
 * move. Each saves its change on a rebuilding pass after that pass recorded
 * it, so a refusal after the save leaves the debt.
 */
const laterLanes: Lane[] = [
	{
		name: "heuristic-dedup",
		saves: true,
		drops: true,
		options: { heuristics: {} },
		executingPercent: 0,
		prepare: flushRide,
		prefix: () => [
			user("read the file twice"),
			...toolArc("dup-a", "read", { path: "a.ts" }, BULK.repeat(700)),
			...toolArc("dup-b", "read", { path: "a.ts" }, BULK.repeat(700)),
			plainAssistant("read it"),
			...padding(),
		],
	},
	{
		name: "m1-refresh",
		saves: true,
		options: {
			injection: { injectionBudgetTokens: 10_000, memoryEnabled: true },
		},
		// An execute pass below the force band refreshes m[1] when it has new
		// content: a memory written in the session, without an epoch change.
		executingPercent: 82,
		// The refresh itself changes m[1] without reporting a rewrite (with or
		// without the saved-change record); only what follows a refused refresh
		// is checked.
		controlUnreported: true,
		prefix: () => {
			const first = user("an early request to check the build");
			refreshedEntry = `entry-${first.timestamp}`;
			return [
				first,
				plainAssistant("the build was checked"),
				user("start the task"),
			];
		},
		prepare: async (f, sessionId) => {
			appendCompartments(f.db, sessionId, [
				{
					sequence: 0,
					startMessage: 1,
					endMessage: 1,
					startMessageId: refreshedEntry,
					endMessageId: refreshedEntry,
					title: "Newly published history",
					content: "The task started with a request to check the build.",
				},
			]);
			signalPiHistoryRefresh(sessionId);
		},
	},
	{
		name: "cut-move",
		saves: true,
		executingPercent: 82,
		prefix: () => {
			const first = user("an early question that history now covers");
			coveredEntry = `entry-${first.timestamp}`;
			return [first, plainAssistant("an early answer"), user("start the task")];
		},
		prepare: async (f, session) => {
			appendCompartments(f.db, session, [
				{
					sequence: 0,
					startMessage: 0,
					endMessage: 1,
					startMessageId: coveredEntry,
					endMessageId: coveredEntry,
					title: "Covered",
					content: "The early question was answered.",
				},
			]);
		},
	},
];
let coveredEntry = "";
let refreshedEntry = "";

describe("lanes the trace could not reach (Pi)", () => {
	for (const lane of laterLanes)
		for (const mode of ["control", "refused", "lkg"] as Mode[])
			test(`${lane.name} ${mode}: no kept thinking behind the change; the rewrite is reported once`, async () => {
				const result = await run(lane, mode);
				// The lane acted: some served request changed bytes in front of the reply.
				expect(result.reached).toBe(true);
				expect(result.problems).toEqual([]);
				if (mode !== "control") expect(result.owedAfterExecuting).toBe(true);
			}, 30_000);
});

describe("the pass-time record comes before a lane's save (Pi)", () => {
	test("a defer pass raises nothing; a permitted pass raises once, at its permission and before its drain saves, and is served", async () => {
		const s = signedSession("save-order");
		await s.f.pass(0, s.prefix);
		await s.f.pass(0, s.full);
		const entry = counters(s.f, s.session).rewriteEpoch;
		let atDrain: number | undefined;
		const restore = __test.setPendingDecisionLogObserverForTests((line) => {
			// Logged right before the queued-drop drain saves anything.
			if (line.startsWith("pending ops WILL APPLY"))
				atDrain = readUnservedRewrite(s.f.db, s.session).rewriteEpoch;
		});
		try {
			await s.f.pass(0, s.full);
			expect(counters(s.f, s.session).rewriteEpoch).toBe(entry);
			s.dropFirst();
			await s.f.pass(90, s.full);
			// The raise is made when the pass gets rebuild permission, in its
			// own write, so it is in the store before the drain saves anything.
			expect(atDrain).toBe(entry + 1);
			expect(counters(s.f, s.session)).toEqual({
				rewriteEpoch: entry + 1,
				servedEpoch: entry + 1,
			});
			expect(owed(s.f, s.session)).toBe(false);
		} finally {
			restore();
		}
	});
});

describe("a debt raised on one model and paid on another (Pi)", () => {
	const notBound = {
		...opus,
		id: "claude-sonnet-4-5",
		name: "claude-sonnet-4-5",
	};
	for (const [from, to, acts] of [
		[notBound, opus, true],
		[opus, notBound, false],
	] as const)
		test(`flush and restart on ${from.id}, then a turn on ${to.id}: the first pass rebuilds and clears the debt`, async () => {
			const session = `unserved-switch-${from.id}`;
			const first = user("PLAIN DROP SOURCE");
			const prefix = [first];
			const reply = signedReply();
			Object.assign(reply, { provider: from.provider, model: from.id });
			const full = [...prefix, reply, user("LATEST")];
			const f = fixture(session, full, from, {});
			const birth = await f.pass(0, prefix, from);
			await f.pass(0, full, from);
			queuePendingOp(
				f.db,
				session,
				messageTag(f, session, first.timestamp as number),
				"drop",
			);
			await f.flush();
			f.restart();
			expect(owed(f, session)).toBe(true);
			const next = [...full, user("continue on the other model")];
			const before = f.results.length;
			const lines: string[] = [];
			const log = spyOn(logger, "sessionLog").mockImplementation(
				(...args: unknown[]) => {
					lines.push(args.slice(1).map(String).join(" "));
				},
			);
			let switched: Message[];
			try {
				switched = await f.pass(0, next, to);
			} finally {
				log.mockRestore();
			}
			const result = f.results.slice(before).at(-1) as {
				bustedThisPass?: boolean;
			};
			// The owed release is asked of the model this request goes to.
			expect(
				lines.some((line) => line.startsWith("saved change not yet served")),
			).toBe(acts);
			expect(result.bustedThisPass).toBe(true);
			// Thinking kept for a model whose signed thinking is not bound to the
			// bytes in front of it is no risk; the signed-thinking binding check
			// applies only to a prefix-bound model.
			if (acts) expect(bindingProblem(birth, switched)).toBeNull();
			const afterIndex = f.results.length;
			const after = await f.pass(0, next, to);
			expect(
				(f.results.slice(afterIndex).at(-1) as { bustedThisPass?: boolean })
					.bustedThisPass,
			).toBe(false);
			expect(JSON.stringify(after)).toBe(JSON.stringify(switched));
			expect(owed(f, session)).toBe(false);
		});
});

// Rule S on Pi and Oh My Pi: one raise per pass at the decision, never taken
// back. A save that a refused pass made is never replayed in front of kept
// thinking, whichever lane made it.
describe("rule S: saves that need no list of lanes (Pi)", () => {
	const lateLanes: Lane[] = [
		{
			name: "late-image",
			saves: true,
			prefix: () => [
				user("look at this"),
				{
					role: "user",
					timestamp: t(),
					content: [
						{ type: "text", text: "old image" },
						{ type: "image", mimeType: "image/png", data: "a".repeat(240) },
					],
				},
				plainAssistant("seen"),
				user("continue"),
			],
			prepare: async (f, session) => {
				const top = Math.max(
					...getTagsBySession(f.db, session).map((tag) => tag.tagNumber),
				);
				insertTag(f.db, session, "late-off-branch", "tool", 10, top + 1);
				updateTagStatus(f.db, session, top + 1, "dropped");
				// An empty flush gives the pass rebuild permission and nothing to drain.
				await f.flush();
			},
		},
	];
	for (const lane of lateLanes)
		for (const omp of [false, true])
			for (const mode of ["refused", "lkg"] as Mode[])
				test(`${lane.name} ${omp ? "(Oh My Pi) " : ""}${mode}: the late strip a refused pass saved is not replayed in front of kept thinking`, async () => {
					const result = await run({ ...lane, omp }, mode);
					expect(result.reached).toBe(true);
					expect(result.problems).toEqual([]);
					expect(result.owedAfterExecuting).toBe(true);
				}, 30_000);

	for (const omp of [false, true])
		test(`a stand-in lane that saves under the permission is covered without touching the counters${omp ? " (Oh My Pi)" : ""}`, async () => {
			const s = signedSession(`stand-in-${omp}`, omp);
			const birth = await s.f.pass(0, s.prefix);
			await s.f.pass(0, s.full);
			const first = s.prefix[0] as Message;
			const tag = messageTag(s.f, s.session, first.timestamp as number);
			// The stand-in lane: a plain store write of a change that later
			// requests render, made where the pass has opened its lanes.
			let laneSaved = false;
			const restoreLane = __test.setMutationGateObserverForTests((gate) => {
				if (laneSaved || !gate.shouldApplyPendingOps) return;
				laneSaved = true;
				updateTagStatus(s.f.db, s.session, tag, "dropped");
			});
			// An empty flush gives the pass rebuild permission and nothing to drain.
			await s.f.flush();
			dropSlot(s.session, "test-force-refusal");
			s.f.failNextAfterPipeline();
			try {
				await expect(s.f.pass(90, s.full)).rejects.toThrow();
			} finally {
				restoreLane();
			}
			expect(laneSaved).toBe(true);
			expect(owed(s.f, s.session)).toBe(true);
			const next = await serve(s.f, "next", 0, s.full);
			const following = await serve(s.f, "following", 0, s.full);
			expect(bindingProblem(birth, next.messages)).toBeNull();
			expect(JSON.stringify(next.messages)).toContain(`[dropped §${tag}§]`);
			expect(next.bust).toBe(true);
			expect(following.bust).toBe(false);
			expect(JSON.stringify(following.messages)).toBe(
				JSON.stringify(next.messages),
			);
			expect(owed(s.f, s.session)).toBe(false);
		});

	for (const omp of [false, true])
		test(`a session stored before the counters existed is not owed on its first pass after the update${omp ? " (Oh My Pi)" : ""}`, async () => {
			const s = signedSession(`upgrade-${omp}`, omp);
			await s.f.pass(0, s.prefix);
			const served = await serve(s.f, "served", 0, s.full);
			updateReplayDocument(s.f.db, s.session, (doc) => {
				delete doc.rewriteEpoch;
				delete doc.servedEpoch;
				return true;
			});
			s.f.restart();
			expect(owed(s.f, s.session)).toBe(false);
			const first = await serve(s.f, "first", 0, s.full);
			expect(first.bust).toBe(false);
			expect(first.messages.some(hasSigned)).toBe(true);
			expect(JSON.stringify(first.messages)).toBe(
				JSON.stringify(served.messages),
			);
		});
});

// A pass that writes a new history head and is refused before it reaches its
// rebuild permission: the head's own write raised the counter, so the next
// pass rebuilds instead of replaying the new head in front of kept thinking.
describe("a head written by a pass refused before its permission (Pi)", () => {
	const headLanes = [
		...lanes.filter((lane) => lane.name === "memory-fold"),
		...laterLanes.filter(
			(lane) => lane.name === "m1-refresh" || lane.name === "cut-move",
		),
	];
	test("every head lane is listed", () => {
		expect(headLanes.map((lane) => lane.name)).toEqual([
			"memory-fold",
			"m1-refresh",
			"cut-move",
		]);
	});
	for (const lane of headLanes)
		test(`${lane.name}: the head's own raise leaves the debt`, async () => {
			const result = await run(lane, "refused-at-head");
			expect(result.reached).toBe(true);
			expect(result.problems).toEqual([]);
			expect(result.owedAfterExecuting).toBe(true);
		}, 30_000);
});
