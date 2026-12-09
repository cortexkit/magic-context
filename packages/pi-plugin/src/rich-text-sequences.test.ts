import { afterAll, afterEach, expect, spyOn, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { insertMemory } from "@magic-context/core/features/magic-context/memory";
import { resolveProjectIdentity } from "@magic-context/core/features/magic-context/memory/project-identity";
import { freezePiContentDecision } from "@magic-context/core/features/magic-context/pi-content-decisions";
import * as settledStore from "@magic-context/core/features/magic-context/pi-rich-text-settled-at";
import {
	getTagsBySession,
	queuePendingOp,
} from "@magic-context/core/features/magic-context/storage";
import { bumpProjectMemoryEpoch } from "@magic-context/core/features/magic-context/storage-project-state";
import {
	readStoredHead,
	readUnservedRewrite,
} from "@magic-context/core/features/magic-context/storage-unserved-rewrite";
import { createTestTempDir } from "@magic-context/core/shared/test-temp-dir";
import {
	fixture,
	type Message,
	opus,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import {
	contentText,
	hostText,
	hostView,
	type RichMessage as Rich,
} from "./__tests__/rich-text-host-view";
import {
	type ModelPassRequest,
	type ModelPassResult,
	mutateRichList,
	runModelCheck,
	runModelPass,
	WRITER_MUTATIONS,
	type WriterMutation,
} from "./__tests__/rich-text-model-process";
import {
	PI_RICH_TEXT_RESEND_REFUSALS,
	PI_RICH_TEXT_STATED_LIMITS,
	type PiRichTextStatedLimit,
} from "./__tests__/rich-text-stated-limits";
import { queuePiIdentityRebuild } from "./pi-tag-identity-repair";
import * as recovery from "./provider-error-recovery-pi";
import * as settleTime from "./rich-text-settle-time-pi";
import { forgetPiRichTextSettleStateForTests } from "./rich-text-settle-time-pi";
import {
	assistantMessage,
	heavyReasoningUsage,
	toolResultMessage,
} from "./test-utils.test";

/*
 * Generated sequences over one Oh My Pi session with rich-text user rows,
 * driven through the real context handler and the real request check.
 *
 * Each sequence is a seeded random walk over: rows of several kinds (no rich
 * text, a plain list, a list with an image, a wrapped paste, an image with an
 * empty first text, a list whose plain copy differs, rows without an entry id,
 * two id-less rows sharing one value, rows whose own text quotes drop
 * placeholder notation), edits (tags, drops, caveman compression,
 * old-reminder strips), pass kinds (main, side, a served replay, a pass that
 * takes the signed-thinking fit retry), store outcomes for the settle-time
 * write and move (stored, failed, committed with a failed confirmation read),
 * restarts, a second process with its own memory over the same store file,
 * another connection holding the writer lock (the writer-admission replay),
 * a store that cannot be read while a replay is prepared, another writer
 * changing a rich list during the pass, branch switches, a clock set back,
 * and a session begun under an older build (rows already sent in the host's
 * form). Time is a model clock (Date.now is replaced), so a seed always
 * produces the same sequence and the same result.
 *
 * On every request a process returns it asserts, with the host's view of each
 * row (__tests__/rich-text-host-view.ts, proven equal to the installed host's
 * formatter in the Oh My Pi host lane):
 *  G1  no text of a row whose drop the store records is anywhere in the
 *      request, and such a row is sent as its placeholder;
 *  ACC a request the request check accepts sends what the plugin prepared: the
 *      plugin's additions in front and behind reach the model, a plain row
 *      sends its edited plain copy, and a pass that does not settle (no stored
 *      settle time) sends every rich row as the host holds it;
 *  G2  every signed thinking block on the wire has, in front of it, exactly the
 *      bytes it had in front of it in the request that produced it (the model
 *      records them when the provider answers);
 *  BUST a main pass that changes bytes of rows already sent reports a cache
 *      rewrite (`bustedThisPass`).
 *
 * The stated limits are named exceptions below, one predicate each.
 * A G2 violation inside an exception is answered the way the provider answers
 * it (a binding rejection, which arms the existing recovery), and the next
 * request must not repeat it.
 *
 * What the model simplifies, against a real session. Each row says what an
 * event stands for, what it leaves out, and where that is covered instead.
 *
 * | Event or part          | The model                                           | Left out, and where it is covered                                   |
 * |------------------------|-----------------------------------------------------|---------------------------------------------------------------------|
 * | Second process         | A worker thread: every plugin module has its own    | An operating-system process boundary and a second host. SQLite      |
 * |                        | state, its handler opens its own connection to the  | locking is per connection, the same across threads and processes.   |
 * |                        | same store file, and it holds stale memory between  | Two real host processes: not covered (the warm-process limit is     |
 * |                        | its passes.                                         | keyed to what that memory cannot see).                              |
 * | Writer lock            | A third connection holds BEGIN IMMEDIATE until the  | Lock holders that keep the lock past the first retry (the pass then |
 * |                        | handler's first retry had its chance to resend.     | ends in a storage refusal): "a warm process's resent request is     |
 * |                        |                                                     | brought up to a drop another process made" and the writer-admission |
 * |                        |                                                     | tests in rich-text-replay-stored-state.test.ts.                     |
 * | Store unreadable       | The tag read fails only while a resent request is   | Other failing reads (native tool state): the same catch in          |
 * |                        | brought up to the store.                            | applyPiStoredStateToReplay; rich-text-replay-stored-state.test.ts.  |
 * | Held tag-identity      | A pending repair record for a message tag, the      | A real second writer renumbering tags: issue-665-hold-review-r2;    |
 * | repair                 | record another writer leaves; the next pass that    | a drop the held replay cannot attribute by address, and the         |
 * |                        | keeps thinking resends or applies the rebuild.      | address-only rule: rich-text-replay-stored-state.test.ts.           |
 * | Other writer           | Changes one rich list between the pass's snapshot   | A change to `content` or to an attachment by another extension:     |
 * |                        | and its settle step (append "", replace text, add,  | the digest covers both (rich-text-settle-time.test.ts, "the record  |
 * |                        | remove, reorder, image attributes), for this pass   | of sent bytes counts content and attachments").                     |
 * |                        | or kept by the host for the passes after.           |                                                                     |
 * | Placeholder notation   | A row whose own text quotes `[dropped §K§]` (K its  | Notation inside a paste body is quoted text like any other.         |
 * |                        | own predicted number, another row's, or none), and  |                                                                     |
 * |                        | a row whose whole text is one placeholder.          |                                                                     |
 * | Queued drops           | Executed by whichever pass comes next: main, side,  | Nothing: a drop first carried out by a pass that is not the next    |
 * |                        | a refused pass, after a restart or a switch.        | served main pass is asserted like any other (no exception).         |
 * | Provider               | Answers with one signed block per request and       | Real signature checks: not covered.                                 |
 * |                        | rejects a block sent behind other bytes.            |                                                                     |
 * | G2 scope               | Asserted for rich rows in front of a block.         | Plain rows belong to their own lanes and tests.                     |
 * | Settle time later than | Not generated: it only releases more thinking.      | rich-text-settle-time.test.ts (the clock tests).                    |
 * | now                    |                                                     |                                                                     |
 * | Rows split by another  | Not generated (the model adds no foreign rows).     | pi-dispatch-foreign-rich-text.test.ts.                              |
 * | extension              |                                                     |                                                                     |
 * | Session meta under the | The fixture's own pre-pass meta write is skipped    | The handler's own writes are not skipped.                           |
 * | writer lock            | while another connection holds the lock.            |                                                                     |
 *
 * The committed run takes a fixed set of seeds. MC_RICH_SEQUENCES=<n> runs
 * seeds 1..n instead (MC_RICH_SEQUENCES_FROM=<k> starts at seed k), and prints,
 * for each assertion or limit that fired, the shortest sequence that reached it.
 */

afterEach(runCleanups);

type Kind =
	| "plain"
	| "richPlain"
	| "reminder"
	| "image"
	| "paste"
	| "emptyFirst"
	| "mismatch"
	| "idless"
	| "pair"
	| "quoted"
	| "exact";

const png = { type: "image", mimeType: "image/png", data: "AAAA" };
const mention = (n: number) => ({
	type: "mention",
	url: `issue://${n}`,
	category: "vcs",
	label: `#${n}`,
});
const imageAtom = (n: number) => ({
	type: "image",
	n,
	ref: n,
	dims: { w: 1, h: 1 },
});
const pasteAtom = (n: number) => ({
	type: "paste",
	n,
	ref: n,
	wrapped: true,
	content: `PASTED BODY ${n}`,
});
const LONG =
	"This is a fairly long old user request that the compressor should shorten considerably";
const REMINDER = "\n<system-reminder>OLD_REMINDER</system-reminder>";

/** What a quoting row's own text holds besides its words. */
type Quote = { number: number; atom: "none" | "image" | "paste" };

/** One user row of a kind; `marker` is a text found in no other row. */
function userRow(
	kind: Kind,
	time: number,
	marker: string,
	long: boolean,
	quote: Quote,
): Rich[] {
	const body = long ? `${marker} ${LONG}` : marker;
	switch (kind) {
		case "plain":
			return [
				{
					role: "user",
					content: [{ type: "text", text: body }],
					timestamp: time,
				},
			];
		case "richPlain":
		case "idless":
			return [
				{
					role: "user",
					content: [{ type: "text", text: `${body} see issue://${time} now` }],
					richText: [`${body} see `, mention(time), " now"],
					timestamp: time,
				},
			];
		case "reminder":
			return [
				{
					role: "user",
					content: [
						{ type: "text", text: `${body} see issue://${time}${REMINDER}` },
					],
					richText: [`${body} see `, mention(time), REMINDER],
					timestamp: time,
				},
			];
		case "image":
			return [
				{
					role: "user",
					content: [{ type: "text", text: `${body} ` }, png],
					richText: [`${body} `, imageAtom(1)],
					timestamp: time,
				},
			];
		case "paste":
			return [
				{
					role: "user",
					content: [{ type: "text", text: `${body} PASTED BODY 3` }],
					richText: [`${body} `, pasteAtom(3)],
					timestamp: time,
				},
			];
		case "emptyFirst":
			return [
				{
					role: "user",
					content: [{ type: "text", text: "" }, png],
					richText: [imageAtom(2)],
					timestamp: time,
				},
			];
		case "mismatch":
			return [
				{
					role: "user",
					content: [{ type: "text", text: ` ${body}${REMINDER}` }],
					richText: `${body}${REMINDER}`,
					timestamp: time,
				},
			];
		case "pair":
			return [" ", ""].map((space) => ({
				role: "user",
				content: [{ type: "text", text: `${space}${body}` }],
				richText: [body],
				timestamp: time,
			}));
		case "quoted":
		case "exact": {
			// Text the person typed that holds drop-placeholder notation: quoted
			// inside a longer message, or the whole message.
			const notation = `[dropped §${quote.number}§]`;
			const text =
				kind === "exact" ? notation : `Example: ${notation}, then ${body}`;
			if (quote.atom === "image")
				return [
					{
						role: "user",
						content: [{ type: "text", text: `${text} ` }, png],
						richText: [`${text} `, imageAtom(4)],
						timestamp: time,
					},
				];
			if (quote.atom === "paste")
				return [
					{
						role: "user",
						content: [{ type: "text", text: `${text} PASTED BODY 5` }],
						richText: [`${text} `, pasteAtom(5)],
						timestamp: time,
					},
				];
			return [
				{
					role: "user",
					content: [{ type: "text", text }],
					richText: [text],
					timestamp: time,
				},
			];
		}
	}
}

// --- The host's view of a message ------------------------------------------

const imagesOf = (message: Message): string[] =>
	Array.isArray(message.content)
		? (message.content as { type?: string; data?: unknown }[])
				.filter((part) => part?.type === "image")
				.map((part) => String(part.data))
		: [];
/** One message as the host sends it, as a comparable string. */
function wire(message: Rich): string {
	if (message.role === "user")
		return JSON.stringify({
			role: "user",
			text: hostText(message),
			images: imagesOf(message),
		});
	if (message.role === "assistant" && Array.isArray(message.content))
		return JSON.stringify({
			role: "assistant",
			content: (message.content as Record<string, unknown>[]).map((part) =>
				part.type === "thinking"
					? { thinking: part.thinking, signature: part.thinkingSignature }
					: part.type === "text"
						? { text: part.text }
						: part.type === "toolCall"
							? { call: part.id, name: part.name, args: part.arguments }
							: { type: part.type },
			),
		});
	return JSON.stringify({
		role: message.role,
		call: message.toolCallId,
		text: contentText(message),
	});
}
// A rendered drop: the placeholder is the whole first text part (behind the
// tag label); text parts the pass adds behind it follow a line break.
const PLACEHOLDER = /^(?:§\d+§ )*\[dropped §\d+§\](?:\n|$)/;
/** Key of a message: role, timestamp and its place among equal ones. */
function keysOf(messages: readonly Message[]): string[] {
	const seen = new Map<string, number>();
	return messages.map((message) => {
		const base = `${String(message.role)}:${String(message.timestamp)}`;
		const count = seen.get(base) ?? 0;
		seen.set(base, count + 1);
		return `${base}:${count}`;
	});
}
/**
 * A row of the history head in the request that produced `block`: one of the
 * leading rows that no message of the conversation held.
 */
const headRow = (block: Block, position: number): boolean =>
	block.found.slice(0, position + 1).every((form) => form === "");
const thinkingSignatures = (message: Message): string[] =>
	message.role === "assistant" && Array.isArray(message.content)
		? (message.content as Record<string, unknown>[]).flatMap((part) =>
				part.type === "thinking" && typeof part.thinkingSignature === "string"
					? [part.thinkingSignature]
					: [],
			)
		: [];

// --- The model -------------------------------------------------------------

function rng(seed: number): () => number {
	let state = seed >>> 0;
	return () => {
		state = (state + 0x6d2b79f5) | 0;
		let t = Math.imul(state ^ (state >>> 15), 1 | state);
		t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
		return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
	};
}

const bindingRejection = {
	role: "assistant",
	provider: opus.provider,
	model: opus.id,
	errorMessage:
		'400 invalid_request_error: messages.1.content.0: Invalid `signature` in `thinking` block. The block is bound to a different conversation. Remove the block, or set `thinking.block_binding.prefix_mismatch_behavior` to "drop_block". Content before this block differs from when it was created, first at `messages.0.content.0`.',
};
const sideTurn = (time: number): Message[] => [
	{
		role: "developer",
		attribution: "agent",
		timestamp: time,
		content:
			"<system-reminder>\nEphemeral side-channel turn; reuses current conversation context.\nTool catalog attached only to keep prompt cache warm; tools NOT available this turn.\nDo NOT emit tool calls; reply plain text only. Tool calls discarded without execution.\n</system-reminder>",
	},
	{
		role: "user",
		content: "side q",
		attribution: "agent",
		timestamp: time + 1,
	},
];

type PassKind = "main" | "side" | "replay" | "fit";
type ProcessName = "first" | "second";

/** A signed thinking block the provider produced, and what stood in front of it. */
interface Block {
	prefix: string[];
	/** The keys of the same messages (keysOf). */
	keys: string[];
	step: number;
	stamp: number;
	/** Stamped ahead of the clock (the clock was ahead when it was made). */
	ahead: boolean;
	/** The process that served the request the block was produced behind. */
	process: ProcessName;
	/** Each message of that request as the pass found it (keysOf order). */
	found: string[];
}

/** Why a queued drop was first executed by a pass that was not the next served main pass. */
type LateDrop = "refused" | "side" | "restart" | "switch";

/** What the exceptions look at when a request breaks an assertion. */
interface PassFacts {
	step: number;
	kind: PassKind;
	process: ProcessName;
	settledAt: number | undefined;
	/** The last restart of this pass's process, and whether it served a main pass since. */
	lastRestart: number;
	mainSinceRestart: boolean;
	/** The step of the last main request this pass's process served before this pass. */
	lastMainOfProcess: number;
	/** The process that served the last main request before this pass. */
	prevMainProcess: ProcessName | undefined;
	/** This pass's process served a main request since its last restart. */
	hasRecord: boolean;
	/** The other process served a main request since this one last did. */
	otherServedSince: boolean;
	pairs: ReadonlySet<number>;
	/** Rows another writer changed during some pass (the saved request may carry the change). */
	otherWriterTargets: ReadonlySet<number>;
	/** A resent request whose store read failed. */
	replayUnreadable: boolean;
	/**
	 * The request was resent as saved: the writer-admission or the held
	 * tag-identity replay.
	 */
	resentAsSaved: boolean;
	/** Rows whose drop was first executed late, and why. */
	lateDrops: ReadonlyMap<number, LateDrop>;
	/**
	 * The rows the last resent request this pass's process served sent with
	 * their text, while no main request of it with rebuild permission has
	 * released that copy since.
	 */
	resentCopyText: ReadonlySet<number> | undefined;
	/** Rows whose placeholder a main request has already sent. */
	placeholderSent: ReadonlySet<number>;
}

/*
 * The stated limits, one predicate each, keyed by the one list of limits
 * (PI_RICH_TEXT_STATED_LIMITS). Each predicate names the limit's exact
 * trigger. `hostFormBefore` says that the row whose bytes changed was, in the
 * earlier request (the one that produced the block, or the last one sent),
 * sent exactly as that pass found it: as Oh My Pi holds it, with another
 * writer's change to its list during that pass.
 */
const G1_LIMITS: Partial<
	Record<PiRichTextStatedLimit, (pass: PassFacts, time: number) => boolean>
> = {
	// A request resent as saved when the store is busy as the turn begins
	// (the writer-admission and held tag-identity replays). Its bytes are
	// asserted instead: the saved request byte for byte (see below).
	busyStoreResend: (pass) => pass.resentAsSaved,
	// While the store cannot be read, a resent request goes out as this
	// process last sent it.
	replayUnreadable: (pass) => pass.replayUnreadable,
	// A process that served a resent request starts its later requests with
	// that copy until a request of it may rebuild. A row the copy sent with its
	// text keeps it there, once the other process has served since (its served
	// request settled the saved drop, so nothing makes this process rebuild).
	warmResentCopy: (pass, time) =>
		pass.resentCopyText?.has(time) === true && pass.otherServedSince,
};
const G2_LIMITS: Partial<
	Record<
		PiRichTextStatedLimit,
		(block: Block, pass: PassFacts, hostFormBefore: boolean) => boolean
	>
> = {
	// A process that already has its own record of the bytes it sent, while
	// the other process has served since: it cannot see what that other
	// request sent, so its next request can keep a block the other request
	// produced behind bytes that have changed since. (A process without a
	// record, after a restart or on its first pass, compares with the saved
	// request instead and has no exception.)
	warmProcess: (block, pass) =>
		block.process !== pass.process && pass.hasRecord && pass.otherServedSince,
	// A block stamped at or after the stored settle time although it was
	// produced before that time.
	clockAhead: (block, pass) =>
		block.ahead &&
		pass.settledAt !== undefined &&
		block.stamp >= pass.settledAt,
	replayUnreadable: (_block, pass) => pass.replayUnreadable,
};
// The same in-memory records serve the cache report.
const BUST_LIMITS: Partial<
	Record<
		PiRichTextStatedLimit,
		(pass: PassFacts, hostFormBefore: boolean) => boolean
	>
> = {
	warmProcess: (pass) =>
		pass.hasRecord &&
		pass.prevMainProcess !== undefined &&
		pass.prevMainProcess !== pass.process,
};
const ACC_LIMITS: Partial<
	Record<PiRichTextStatedLimit, (time: number, pass: PassFacts) => boolean>
> = {
	// Two id-less rows sharing one value, or a row another writer changed
	// after the pass began: the pass cannot tell which original it is, so it
	// leaves the row's rich text as it found it. Acceptance only: a drop is
	// asserted by G1 before this is asked.
	notFound: (time, pass) =>
		pass.pairs.has(time) || pass.otherWriterTargets.has(time),
};

/*
 * A resent request is always served when the handler can build one, except
 * where the plugin refuses on purpose (worded for a person in
 * PI_RICH_TEXT_RESEND_REFUSALS). One such case belongs to the rich-row
 * handling's resent request: a stored drop of a message without an entry id
 * that the saved request carries, when several of its messages share that
 * message's timestamp and role, cannot be placed, so the request is not
 * resent. (The drop's tag may be re-keyed to an entry id by the pass that
 * runs after the refusal, so the test reads the dropped rows by timestamp.)
 */
const REPLAY_REFUSALS = {
	unplacedDrop: (
		input: readonly Message[],
		dropped: readonly number[],
		reported: readonly { time: number; count: number }[],
	) =>
		dropped.some(
			(time) =>
				input.filter((row) => row.role === "user" && row.timestamp === time)
					.length >= 2,
		) ||
		// The resent request is the saved request with the host's newest
		// messages behind it, so it can hold a message the pass's input holds
		// once in two places; the refusal names the timestamp and the count.
		reported.some(
			({ time, count }) =>
				count >= 2 && input.some((row) => row.timestamp === time),
		),
};

/** Every limit the generated test can excuse. */
const SEQUENCE_TEST_LIMITS = [
	...new Set([
		...Object.keys(G1_LIMITS),
		...Object.keys(G2_LIMITS),
		...Object.keys(BUST_LIMITS),
		...Object.keys(ACC_LIMITS),
	]),
] as PiRichTextStatedLimit[];

interface Failure {
	assertion: string;
	seed: number;
	step: number;
	events: string[];
	detail: string;
}
interface Outcome {
	failure?: Failure;
	/** Exceptions used, once per occurrence (stated limits and resend refusals). */
	limits: string[];
	/** Each excused break, as "<assertion> <key>". */
	excused: string[];
	/** A second process served a request in this sequence. */
	twoProcesses: boolean;
	requests: number;
	/** The exception triggers this sequence generated (whether or not one was needed). */
	had: Set<string>;
	/** Dropped rows checked by G1. */
	droppedRows: number;
	/**
	 * The record of saved changes no served request has carried, as each pass
	 * found and left it: passes that found a change owed, passes after which
	 * the record was raised or settled, and passes that wrote a new history head.
	 */
	mark: { owedAtEntry: number; raised: number; settled: number; heads: number };
}

const ROW_KINDS: readonly Kind[] = [
	"plain",
	"richPlain",
	"richPlain",
	"reminder",
	"image",
	"paste",
	"emptyFirst",
	"mismatch",
	"idless",
	"pair",
	"quoted",
	"exact",
];

// --- The two processes -----------------------------------------------------

/** One Oh My Pi process on the session: its own handler, memory and connection. */
interface ModelProcess {
	name: ProcessName;
	pass(request: ModelPassRequest): Promise<ModelPassResult>;
	check(served: Message[]): Promise<boolean>;
	flush(clock: number): Promise<void>;
	restart(clock: number): Promise<void>;
	reject(clock: number): Promise<void>;
}

let secondWorker: Worker | undefined;
let nextCall = 0;
const pendingCalls = new Map<
	number,
	{ resolve: (value: unknown) => void; reject: (error: Error) => void }
>();
function callSecond<T>(request: Record<string, unknown>): Promise<T> {
	if (!secondWorker) {
		secondWorker = new Worker(
			new URL("./__tests__/rich-text-model-worker.ts", import.meta.url).href,
		);
		secondWorker.onmessage = (
			event: MessageEvent<{ id: number; value?: unknown; error?: string }>,
		) => {
			const call = pendingCalls.get(event.data.id);
			pendingCalls.delete(event.data.id);
			if (event.data.error !== undefined)
				call?.reject(new Error(`second process: ${event.data.error}`));
			else call?.resolve(event.data.value);
		};
	}
	nextCall += 1;
	const id = nextCall;
	return new Promise<T>((resolve, reject) => {
		pendingCalls.set(id, {
			resolve: resolve as (value: unknown) => void,
			reject,
		});
		secondWorker?.postMessage({ id, request });
	});
}
afterAll(() => {
	void secondWorker?.terminate();
	secondWorker = undefined;
});

async function runSequence(seed: number, length: number): Promise<Outcome> {
	const random = rng(seed);
	const chance = (p: number) => random() < p;
	// Events added later draw from their own stream, so the events above keep
	// the sequence each seed has always produced.
	const headRandom = rng(seed ^ 0x5bd1e995);
	const pick = <T>(items: readonly T[]): T =>
		items[Math.floor(random() * items.length)] as T;
	let clock = 1_900_000_000_000;
	const dateNow = spyOn(Date, "now").mockImplementation(() => clock);
	const session = `rich-seq-${seed}`;
	const caveman = chance(0.4);
	// A sequence with a store file can have a second process and another
	// connection holding the writer lock; the others keep the store in memory.
	const shared = chance(0.4);
	const temp = shared ? createTestTempDir("rich-seq-") : undefined;
	const path = temp ? join(temp.dir, "context.db") : undefined;
	const options = {
		scheduler: { executeThresholdPercentage: 65 },
		// Memories are on, so a saved memory changes the history head: the
		// second of the two ways a saved change raises the record of changes no
		// served request has carried (the other is a pass's rebuild permission).
		injection: { injectionBudgetTokens: 10_000, memoryEnabled: true },
		...(caveman
			? { heuristics: { caveman: { enabled: true, minChars: 20 } } }
			: {}),
	};
	const f = fixture(session, [], opus, options, true, path);
	const first: ModelProcess = {
		name: "first",
		pass: (request) => runModelPass(f, session, request),
		check: (served) => runModelCheck(f, served),
		flush: async () => f.flush(),
		restart: async () => {
			f.restart();
			forgetPiRichTextSettleStateForTests(f.db);
		},
		reject: async () => {
			recovery.handlePiProviderFailure({
				db: f.db,
				sessionId: session,
				message: bindingRejection,
			});
		},
	};
	let secondOpen = false;
	const second: ModelProcess = {
		name: "second",
		pass: (request) => callSecond({ op: "pass", request }),
		check: (served) => callSecond({ op: "check", served, clock }),
		flush: async (at) => {
			await callSecond({ op: "flush", clock: at });
		},
		restart: async (at) => {
			await callSecond({ op: "restart", clock: at });
		},
		reject: async (at) => {
			await callSecond({ op: "reject", message: bindingRejection, clock: at });
		},
	};
	let active = first;
	const events: string[] = [
		`seed ${seed}${caveman ? ", caveman on" : ""}${shared ? ", store file" : ""}`,
	];
	const limits: string[] = [];
	const excused: string[] = [];
	const had = new Set<string>();
	let droppedRows = 0;
	const mark = { owedAtEntry: 0, raised: 0, settled: 0, heads: 0 };
	const blocks = new Map<string, Block>();
	const pairs = new Set<number>();
	/** Every pair's timestamp, with or without entry ids. */
	const pairTimes = new Set<number>();
	const writerTargets = new Set<number>();
	const idless = new Set<number>();
	const exactRows = new Set<number>();
	const markers = new Map<number, string>();
	let history: Rich[] = [];
	let prevServed:
		| {
				keys: string[];
				wires: string[];
				found: string[];
				process: ProcessName;
		  }
		| undefined;
	/** Every form in which a main request sent each message. */
	const servedWires = new Map<string, Set<string>>();
	const processes: Record<
		ProcessName,
		{ lastRestart: number; mainSinceRestart: boolean; lastMain: number }
	> = {
		first: {
			lastRestart: Number.NEGATIVE_INFINITY,
			mainSinceRestart: true,
			lastMain: Number.NEGATIVE_INFINITY,
		},
		second: {
			lastRestart: Number.NEGATIVE_INFINITY,
			mainSinceRestart: true,
			lastMain: Number.NEGATIVE_INFINITY,
		},
	};
	let rejected: string | undefined;
	let executeNext = false;
	/** Rows of the last flush not yet dropped, and what happened since the flush. */
	let flushed: { rows: Set<number>; lost?: LateDrop } | undefined;
	const lateDrops = new Map<number, LateDrop>();
	/**
	 * Per process, the rows the last resent request it served sent with their
	 * text, until it serves a main request with rebuild permission (which
	 * releases the resent copy its later requests start with).
	 */
	const resentCopy: Record<ProcessName, Set<number> | undefined> = {
		first: undefined,
		second: undefined,
	};
	const placeholderSent = new Set<number>();
	/** Rows whose placeholder each process has sent in a main request. */
	const placeholderSentBy: Record<ProcessName, Set<number>> = {
		first: new Set(),
		second: new Set(),
	};
	let fitDone = false;
	let toolResultNext = false;
	let aheadNext = false;
	let requests = 0;
	const fail = (assertion: string, step: number, detail: string): Outcome => ({
		failure: { assertion, seed, step, events: [...events], detail },
		limits,
		excused,
		twoProcesses: secondOpen,
		requests,
		had,
		droppedRows,
		mark,
	});
	const settledAt = () =>
		settledStore.readPiRichTextRowsSettledAt(f.db, session);
	const tagsNow = () => getTagsBySession(f.db, session);
	/** Rows whose drop the store records, by timestamp (pairs excluded). */
	const droppedTimes = () =>
		new Set(
			tagsNow().flatMap((tag) => {
				if (tag.type !== "message" || tag.status !== "dropped") return [];
				const time = Number(/(\d{13})/.exec(tag.messageId)?.[1]);
				return Number.isFinite(time) && !pairTimes.has(time) ? [time] : [];
			}),
		);
	const addRow = (kind: Kind) => {
		const marker = `R${clock}~`;
		const highest = Math.max(0, ...tagsNow().map((tag) => tag.tagNumber));
		const quote: Quote = {
			// The row's own number is the next one or the one after (the
			// answer in front of it may take one first), another row's, or none.
			number: pick([highest + 1, highest + 2, Math.max(1, highest), 9_999]),
			atom: pick(["none", "image", "paste"] as const),
		};
		const rows = userRow(kind, clock, marker, caveman && chance(0.5), quote);
		if (kind === "pair") {
			pairs.add(clock);
			had.add("notFound");
			pairTimes.add(clock);
		}
		if (kind === "pair" || kind === "idless") idless.add(clock);
		if (kind === "exact") exactRows.add(clock);
		if (kind !== "pair" && kind !== "emptyFirst" && kind !== "exact")
			markers.set(clock, marker);
		history.push(...rows);
		events.push(
			`row ${kind}${kind === "quoted" || kind === "exact" ? ` (§${quote.number}§, ${quote.atom})` : ""}`,
		);
	};
	const answer = (out: Rich[], step: number, found: string[]) => {
		const stamp = aheadNext ? clock + 500_000 : clock + 500;
		const block: Block = {
			prefix: out.map(wire),
			keys: keysOf(out),
			step,
			stamp,
			ahead: aheadNext,
			process: active.name,
			found,
		};
		aheadNext = false;
		const sig = `sig-${seed}-${step}`;
		blocks.set(sig, block);
		const meta = { api: opus.api, provider: opus.provider, model: opus.id };
		if (!fitDone && step >= 3 && chance(0.06)) {
			fitDone = true;
			toolResultNext = true;
			history.push(
				assistantMessage("", stamp, {
					...meta,
					stopReason: "toolUse",
					usage: heavyReasoningUsage(),
					content: [
						{
							type: "thinking",
							thinking: "heavy thought ".repeat(20_000),
							thinkingSignature: sig,
						},
						{
							type: "toolCall",
							id: `fit-${step}`,
							name: "read",
							arguments: { path: "a.ts" },
						},
					],
				}) as Message,
				toolResultMessage(
					`fit-${step}`,
					"LARGE FIT RESULT ".repeat(12_000),
					stamp + 1,
				) as Message,
			);
			events.push(
				"answer: heavy tool call (the next pass may take the fit retry)",
			);
			return;
		}
		const thinking = chance(0.85);
		history.push(
			assistantMessage(`ANSWER-${step}`, stamp, {
				...meta,
				...(thinking
					? {
							usage: heavyReasoningUsage(),
							content: [
								{
									type: "thinking",
									thinking: `THINK-${step}`,
									thinkingSignature: sig,
								},
								{ type: "text", text: `ANSWER-${step}` },
							],
						}
					: {}),
			}) as Message,
		);
	};
	const request = (
		percent: number,
		input: Rich[],
		extra: Partial<ModelPassRequest> = {},
	): ModelPassRequest => ({
		percent,
		input,
		clock,
		store: "stored",
		failNext: false,
		lockWriter: false,
		unreadable: false,
		idless: [...idless],
		pairTimes: [...pairTimes],
		path,
		...extra,
	});

	// A session begun under an older build: that build sent its rich rows in
	// the host's form (it had no settle step and no settle time), and the
	// answer's thinking was produced behind them. The older build's pass is the
	// handler with the settle decision answering "do not settle".
	const olderBuild = chance(0.4);

	try {
		if (olderBuild) {
			clock += 1_000;
			addRow(pick(["richPlain", "image", "reminder", "paste"] as const));
			const older = spyOn(
				settleTime,
				"decidePiRichTextSettle",
			).mockImplementation(() => ({
				settle: false,
				settledAt: undefined,
				firstAfterUnsettled: false,
			}));
			try {
				const result = await first.pass(request(0, [...history]));
				const out = result.out;
				if (!out) throw new Error(`older build refused: ${result.refused}`);
				events.push("an older build sent the rows above in the host's form");
				const keys = keysOf(out);
				const found = keys.map((key) => {
					const index = keysOf(history).indexOf(key);
					return index < 0 ? "" : wire(history[index] as Rich);
				});
				prevServed = { keys, wires: out.map(wire), found, process: "first" };
				for (const [index, key] of keys.entries())
					servedWires.set(key, new Set([wire(out[index] as Rich)]));
				answer(out, -2, found);
			} finally {
				older.mockRestore();
			}
			// The update to this build is a restart.
			await first.restart(clock);
			processes.first.lastRestart = -1;
			processes.first.mainSinceRestart = false;
			had.add("restart (event)");
		}
		for (let step = 0; step < length; step += 1) {
			clock += 1_000;
			const tags = () =>
				tagsNow().filter(
					(tag) => tag.type === "message" && tag.status === "active",
				);
			// Events before the pass.
			if (chance(0.2) && tags().length > 0) {
				const chosen = [pick(tags())];
				if (chance(0.3)) chosen.push(pick(tags()));
				for (const tag of chosen)
					queuePendingOp(f.db, session, tag.tagNumber, "drop");
				await active.flush(clock);
				executeNext = true;
				// A flush before the drops of an earlier one were first sent adds to
				// them; whatever made the earlier ones late still holds for them.
				const rows = new Set(
					chosen.flatMap((tag) => {
						const time = Number(/(\d{13})/.exec(tag.messageId)?.[1]);
						return Number.isFinite(time) ? [time] : [];
					}),
				);
				if (flushed?.lost)
					for (const time of flushed.rows)
						if (!lateDrops.has(time)) {
							lateDrops.set(time, flushed.lost);
							had.add(`late drop: ${flushed.lost} (event)`);
						}
				flushed = { rows: new Set([...(flushed?.rows ?? []), ...rows]) };
				events.push(`drop ${chosen.map((tag) => tag.messageId).join(",")}`);
			}
			// An old-reminder strip decided for a row (the decision a strip pass
			// records), set only in front of a pass that rebuilds signed thinking
			// anyway: the model sets the decision without the pass that would have
			// made it, so on any other pass its first application would change
			// bytes without that pass's own release and cache report.
			if (toolResultNext && chance(0.5) && tags().length > 0) {
				const tag = pick(tags());
				freezePiContentDecision(f.db, session, "reminder-strip", tag.messageId);
				events.push(`reminder strip decided for ${tag.messageId}`);
				prevServed = undefined;
			}
			const store = chance(0.15)
				? pick(["failed", "unconfirmed"] as const)
				: "stored";
			const processRoll = random();
			if (processRoll < 0.06) {
				await active.restart(clock);
				processes[active.name].lastRestart = step;
				processes[active.name].mainSinceRestart = false;
				if (flushed) flushed.lost ??= "restart";
				events.push(`restart of the ${active.name} process`);
				had.add("restart (event)");
			} else if (shared && processRoll < 0.16) {
				const next = active === first ? second : first;
				if (next === second && !secondOpen) {
					await callSecond({ op: "open", session, path, options, clock });
					secondOpen = true;
				}
				active = next;
				if (flushed) flushed.lost ??= "switch";
				events.push(
					`the ${active.name} process, already open, takes the next pass`,
				);
				had.add("warmProcess");
			}
			if (chance(0.06)) {
				const ends = history.flatMap((message, index) =>
					message.role === "assistant" && index < history.length - 1
						? [index]
						: [],
				);
				if (ends.length > 0 && !toolResultNext) {
					const end = pick(ends);
					history = history.slice(0, end + 1);
					if (history.at(-1)?.role !== "assistant") toolResultNext = true;
					prevServed = undefined;
					events.push(`branch switch to the turn ending at message ${end}`);
				}
			}
			if (chance(0.06) && pairs.size > 0) {
				const time = pick([...pairs]);
				pairs.delete(time);
				idless.delete(time);
				events.push(`the host gives the two rows at ${time} entry ids`);
			}
			// Another writer committed tag numbers this session never sent: the
			// next pass that keeps signed thinking resends the served prefix
			// (the held tag-identity replay) or applies the declared rebuild.
			if (chance(0.05) && tags().length > 0) {
				const tag = pick(tags());
				queuePiIdentityRebuild(f.db, session, {
					key: `held-${clock}`,
					kept: tag.tagNumber,
					removed: [],
					kind: "message",
				});
				events.push(
					`another writer committed tag numbers that were never sent (a held repair of ${tag.messageId})`,
				);
			}
			if (chance(0.03)) {
				aheadNext = true;
				events.push("the clock is ahead when the next answer is made");
				had.add("clockAhead");
			}
			// A memory is saved: the next pass that may rebuild the history head
			// writes a new one, and that write raises the record of saved changes
			// no served request has carried, in its own transaction.
			if (headRandom() < 0.06) {
				const project = resolveProjectIdentity(process.cwd());
				insertMemory(f.db, {
					projectPath: project,
					category: "USER_DIRECTIVES",
					content: `Directive saved at ${clock}`,
				} as never);
				bumpProjectMemoryEpoch(f.db, project);
				events.push("a memory is saved (the history head changes)");
				had.add("memory saved (event)");
			}
			let kind: PassKind = toolResultNext
				? "fit"
				: pick(["main", "main", "main", "main", "side", "replay"] as const);
			toolResultNext = false;
			if ((kind === "side" || kind === "replay") && history.length === 0)
				kind = "main";
			if (kind !== "side" && kind !== "fit") addRow(pick(ROW_KINDS));
			const richRows = history.filter(
				(row) => row.role === "user" && row.richText,
			);
			const writer =
				kind !== "side" && richRows.length > 0 && chance(0.08)
					? {
							target: pick(richRows).timestamp as number,
							mutation: pick(WRITER_MUTATIONS) as WriterMutation,
							tag: `W${clock}`,
							kept: chance(0.5),
						}
					: undefined;
			if (writer) {
				writerTargets.add(writer.target);
				had.add("notFound");
				events.push(
					`another writer changes the rich list of row ${writer.target} during the pass (${writer.mutation}${writer.kept ? ", kept by the host" : ""})`,
				);
			}
			const lockWriter = shared && kind !== "side" && chance(0.1);
			const unreadable = lockWriter && chance(0.3);
			if (lockWriter)
				events.push(
					`another connection holds the writer lock as the pass begins${unreadable ? "; the store cannot be read for a resent request" : ""}`,
				);
			if (unreadable) had.add("replayUnreadable");
			const input =
				kind === "side" ? [...history, ...sideTurn(clock + 1)] : [...history];
			const percent = executeNext ? 90 : kind === "fit" ? 66 : 0;
			events.push(
				`${kind} pass by the ${active.name} process${percent ? ` at ${percent}%` : ""}${store !== "stored" ? `, settle-time write ${store}` : ""}`,
			);
			const before = settledAt();
			const markBefore = readUnservedRewrite(f.db, session);
			const headBefore = readStoredHead(f.db, session);
			const result = await active.pass(
				request(percent, input, {
					store,
					failNext: kind === "replay",
					lockWriter,
					unreadable,
					...(writer ? { writer } : {}),
				}),
			);
			if (result.refused) events.push(`  refused: ${result.refused}`);
			if (TRACE)
				events.push(
					`    logs: ${result.sessionLogs
						.filter((line) => /rich text|LKG|replay|recovery|strip/i.test(line))
						.join(" | ")
						.slice(0, 2000)}`,
				);
			// The held tag-identity replay matches drops by address only and,
			// when one cannot be placed, leaves the declared rebuild to serve: no
			// turn is refused there. The other two replays refuse only for a drop
			// of a message without an entry id that is ambiguous.
			if (
				[...result.logs, ...result.sessionLogs].some(
					(line) =>
						line.includes(
							"cannot be attributed to a message of the saved request",
						) && !line.includes("held identity rebuild"),
				)
			) {
				const fallbackDropped = tagsNow().flatMap((tag) =>
					tag.type === "message" && tag.status === "dropped"
						? [Number(/(\d{13})/.exec(tag.messageId)?.[1])]
						: [],
				);
				const reported = [...result.logs, ...result.sessionLogs].flatMap(
					(line) =>
						[...line.matchAll(/(\d{13})\/user: (\d+) messages/g)].map(
							(match) => ({
								time: Number(match[1]),
								count: Number(match[2]),
							}),
						),
				);
				if (!REPLAY_REFUSALS.unplacedDrop(input, fallbackDropped, reported))
					return fail(
						"a resent request is refused for a drop it could place",
						step,
						`the dropped rows without an entry id are ${JSON.stringify(fallbackDropped)}`,
					);
				events.push(
					"  the resent request is not sent: a drop cannot be placed",
				);
				had.add("replayRefused (unplacedDrop)");
				limits.push("replayRefused (unplacedDrop)");
				excused.push("REFUSE replayRefused (unplacedDrop)");
			}
			if (result.replayed) {
				if (kind !== "replay")
					events.push(
						`  the handler served a replay${result.admission ? " (writer admission)" : result.held ? " (held tag-identity replay)" : ""}`,
					);
				if (kind !== "side") kind = "replay";
			}
			if (writer?.kept && result.written) {
				// The host keeps the other writer's change for the passes after.
				for (const row of history)
					if (row.timestamp === writer.target && row.richText)
						row.richText = mutateRichList(
							row.richText,
							writer.mutation,
							writer.tag,
						);
			}
			const settledAfter = settledAt();
			const markAfter = readUnservedRewrite(f.db, session);
			const headAfter = readStoredHead(f.db, session);
			if (markBefore.owed) mark.owedAtEntry += 1;
			if (markAfter.rewriteEpoch > markBefore.rewriteEpoch) mark.raised += 1;
			if (markAfter.servedEpoch > markBefore.servedEpoch) mark.settled += 1;
			if (
				headAfter.m0 !== headBefore.m0 ||
				headAfter.m1 !== headBefore.m1 ||
				headAfter.cut !== headBefore.cut
			)
				mark.heads += 1;
			const state = processes[active.name];
			const mainBefore = state.mainSinceRestart;
			const lastMainOfProcess = state.lastMain;
			const prevMainProcess = prevServed?.process;
			const out = result.out;
			// The flush records the drops in the store at once; the first served
			// main pass after it is the one that should first send them. When a
			// pass before it was refused or was a side pass, or a restart or a
			// switch lost the flush's signal, the drops are first sent late.
			const droppedNow = droppedTimes();
			if (flushed) {
				if (out && flushed.lost)
					for (const time of flushed.rows) {
						if (lateDrops.has(time)) continue;
						lateDrops.set(time, flushed.lost);
						had.add(`late drop: ${flushed.lost} (event)`);
						events.push(
							`  the drop of row ${time} is first sent late (${flushed.lost})`,
						);
					}
				if (out && (kind === "main" || kind === "fit")) flushed = undefined;
				else flushed.lost ??= !out || kind === "replay" ? "refused" : "side";
			}
			executeNext = flushed !== undefined;
			if (!out) continue;
			if (kind !== "side") {
				state.mainSinceRestart = true;
				state.lastMain = step;
			}
			requests += 1;
			const facts: PassFacts = {
				step,
				kind,
				process: active.name,
				settledAt: settledAfter,
				lastRestart: state.lastRestart,
				mainSinceRestart: mainBefore,
				lastMainOfProcess,
				prevMainProcess,
				hasRecord:
					lastMainOfProcess > Number.NEGATIVE_INFINITY &&
					lastMainOfProcess >= state.lastRestart,
				otherServedSince:
					processes[active.name === "first" ? "second" : "first"].lastMain >
					lastMainOfProcess,
				pairs,
				otherWriterTargets: writerTargets,
				replayUnreadable: result.replayed && result.unreadableHits > 0,
				resentAsSaved: result.admission || result.held,
				lateDrops,
				placeholderSent,
				resentCopyText: resentCopy[active.name],
			};
			if (result.replayed)
				resentCopy[active.name] = new Set(
					out.flatMap((row) =>
						row.role === "user" && !PLACEHOLDER.test(contentText(row))
							? [row.timestamp as number]
							: [],
					),
				);
			else if ((kind === "main" || kind === "fit") && result.permitted === true)
				resentCopy[active.name] = undefined;
			const settles =
				before !== undefined || (kind !== "side" && store === "stored");
			const inputKeys = keysOf(input);
			const inputByKey = new Map(
				inputKeys.map((key, index) => [key, input[index] as Rich]),
			);
			const outKeys = keysOf(out);
			const wires = out.map(wire);
			// Each message as the pass found it: the host's row, with another
			// writer's change to its list during the pass.
			const found = outKeys.map((key) => {
				const source = inputByKey.get(key);
				if (!source) return "";
				return writer && result.written && source.timestamp === writer.target
					? wire({ ...source, richText: result.written })
					: wire(source);
			});

			// A request resent as saved is the process's saved request as the
			// pass began, byte for byte, with the host's newest messages behind
			// it; only a stale copy's release can have removed signed thinking
			// (and then every block is gone).
			if (facts.resentAsSaved) {
				const saved =
					result.savedBefore === undefined
						? undefined
						: (JSON.parse(result.savedBefore) as Message[]);
				const prefix = out.slice(0, saved?.length ?? 0);
				const unsigned = (list: readonly Message[]) =>
					JSON.stringify(
						list.map((message) =>
							message.role === "assistant" && Array.isArray(message.content)
								? {
										...message,
										content: (message.content as Message[]).filter(
											(part) =>
												part.type !== "thinking" &&
												part.type !== "redactedThinking" &&
												part.type !== "redacted_thinking",
										),
									}
								: message,
						),
					);
				const same =
					saved !== undefined &&
					(JSON.stringify(prefix) === JSON.stringify(saved) ||
						(!out.some((message) => thinkingSignatures(message).length > 0) &&
							unsigned(prefix) === unsigned(saved)));
				if (!same)
					return fail(
						"a request resent as saved differs from the saved request",
						step,
						saved === undefined
							? "no saved request before the pass"
							: `first difference at message ${prefix.findIndex((message, index) => JSON.stringify(message) !== JSON.stringify(saved[index]))}`,
					);
			}

			// G1: a row whose drop the store records is sent as its placeholder,
			// and none of its text is anywhere in the request. A row whose plain
			// copy is a placeholder (other than one the person typed as the whole
			// message) is sent as that placeholder.
			const g1Limit = (time: number, notRendered: boolean) =>
				(
					Object.entries(G1_LIMITS) as [
						PiRichTextStatedLimit,
						(pass: PassFacts, time: number) => boolean,
					][]
				).find(
					([key, applies]) =>
						// A resent copy holds the row as it was sent before the drop:
						// its text, never a rich copy in place of a placeholder.
						(key !== "warmResentCopy" || notRendered) && applies(facts, time),
				)?.[0];
			for (const [index, row] of out.entries()) {
				if (row.role !== "user") continue;
				const time = row.timestamp as number;
				const plain = contentText(row);
				const storeDropped = droppedNow.has(time);
				const looksDropped = PLACEHOLDER.test(plain) && !exactRows.has(time);
				if (!storeDropped && !looksDropped) continue;
				droppedRows += 1;
				let problem:
					| { name: string; detail: string; notRendered?: boolean }
					| undefined;
				if (storeDropped && !PLACEHOLDER.test(plain))
					problem = {
						name: "G1 a row the store records as dropped is sent with its text",
						detail: `row ${outKeys[index]} is dropped in the store but its plain copy is ${JSON.stringify(plain.slice(0, 80))}`,
						notRendered: true,
					};
				else if (hostText(row) !== plain)
					problem = {
						name: "G1 a dropped row's rich copy is sent",
						detail: `row ${outKeys[index]} is dropped in its plain copy but the host sends ${JSON.stringify(hostText(row).slice(0, 80))}`,
					};
				const marker = storeDropped ? markers.get(time) : undefined;
				const holder = marker
					? out.find((message) => wire(message).includes(marker))
					: undefined;
				if (!problem && holder)
					problem = {
						name: "G1 a dropped row's text is elsewhere in the request",
						detail: `the text of dropped row ${outKeys[index]} is still sent in ${String(holder.role)} ${String(holder.timestamp)}`,
					};
				if (!problem) continue;
				const limit = g1Limit(time, problem.notRendered === true);
				if (limit) {
					limits.push(limit);
					excused.push(`G1 ${limit}`);
					continue;
				}
				return fail(
					problem.name,
					step,
					`${problem.detail}${TRACE ? ` :: ${result.sessionLogs.join(" | ")}` : ""}`,
				);
			}

			// ACC: a request the check accepts sends what the plugin prepared.
			const accepted = await active.check(hostView(out));
			events.push(`  sent; request check ${accepted ? "accepts" : "stops"}`);
			if (TRACE) {
				events.push(
					`    T before ${String(before)} after ${String(settledAfter)} mark ${String(result.marked)} busted ${String(result.busted)} logs ${result.logs.join(" | ").slice(0, 400)}`,
				);
				for (const row of out)
					events.push(
						`    ${String(row.role)} ${String(row.timestamp)} ${row.richText ? `rich=${JSON.stringify(row.richText).slice(0, 60)} ` : ""}${row.role === "user" ? `plain=${JSON.stringify(contentText(row).slice(0, 50))}` : `thinking=${thinkingSignatures(row).join(",")}`}`,
					);
			}
			if (accepted)
				for (const [index, row] of out.entries()) {
					if (row.role !== "user") continue;
					const source = inputByKey.get(outKeys[index] as string);
					if (!source?.richText) continue;
					const cin = contentText(source);
					const hin = hostText(source);
					const cout = contentText(row);
					const hout = hostText(row);
					if (PLACEHOLDER.test(cout)) continue;
					let problem: string | undefined;
					if (kind === "replay") {
						const same = servedWires
							.get(outKeys[index] as string)
							?.has(wires[index] as string);
						if (!same && !(cout === cin && hout === hin))
							problem =
								"a replayed row is neither as last sent nor as the host holds it";
					} else if (!settles) {
						if (
							JSON.stringify(row.richText) !== JSON.stringify(source.richText)
						)
							problem = "a pass without a settle time changed a rich row";
					} else if (hin === cin) {
						if (hout !== cout)
							problem =
								"the plugin's edits to a plain row do not reach the model";
					} else if (cout === cin) {
						if (hout !== hin) problem = "an unchanged kept row is sent changed";
					} else {
						let found = false;
						for (let split = 0; split + cin.length <= cout.length; split += 1) {
							if (!cout.startsWith(cin, split)) continue;
							const expected =
								cout.slice(0, split) + hin + cout.slice(split + cin.length);
							if (hout === expected) found = true;
						}
						if (!found)
							problem =
								"the plugin's additions to a kept row do not reach the model, or its text was edited inside";
					}
					if (!problem) continue;
					const limit = (
						Object.entries(ACC_LIMITS) as [
							PiRichTextStatedLimit,
							(time: number, pass: PassFacts) => boolean,
						][]
					).find(([, applies]) => applies(row.timestamp as number, facts))?.[0];
					if (limit) {
						limits.push(limit);
						excused.push(`ACC ${limit}`);
						continue;
					}
					return fail(
						`ACC ${problem}`,
						step,
						`${problem}: row ${outKeys[index]} prepared ${JSON.stringify(cout.slice(0, 80))} host sends ${JSON.stringify(hout.slice(0, 80))}`,
					);
				}

			// G2: every signed block stands behind the bytes it was produced behind.
			let rejectedNow: string | undefined;
			for (const [index, message] of out.entries()) {
				for (const sig of thinkingSignatures(message)) {
					if (sig === rejected)
						return fail(
							"G2 a rejected block is sent again",
							step,
							`block ${sig} was rejected by the provider on the last request and is sent again`,
						);
					const block = blocks.get(sig);
					if (!block) continue;
					// The rich rows in front of the block: each must be sent exactly as
					// in the request that produced the block. (Bytes of other messages
					// belong to the lanes that edit them, not to this test.)
					// The history head (the rows the plugin puts in front of the
					// conversation) is checked too: a saved head change is one of the
					// changes the record of unserved saved changes covers.
					const inFront = outKeys.slice(0, index);
					const changedRow = block.keys.find((key, position) => {
						if (
							!key.startsWith("user:") ||
							(!inputByKey.get(key)?.richText && !headRow(block, position))
						)
							return false;
						const now = inFront.indexOf(key);
						return now < 0 || wires[now] !== block.prefix[position];
					});
					if (changedRow === undefined) continue;
					const source = inputByKey.get(changedRow);
					const was = block.prefix[block.keys.indexOf(changedRow)];
					const nowIndex = inFront.indexOf(changedRow);
					// Sent in the host's form: as the pass that produced the block
					// found the row.
					const hostFormBefore =
						source !== undefined &&
						was === block.found[block.keys.indexOf(changedRow)];
					const limit = (
						Object.entries(G2_LIMITS) as [
							PiRichTextStatedLimit,
							(
								block: Block,
								pass: PassFacts,
								hostFormBefore: boolean,
							) => boolean,
						][]
					).find(([, applies]) => applies(block, facts, hostFormBefore))?.[0];
					if (!limit)
						return fail(
							source === undefined
								? "G2 a block is sent behind another history head"
								: "G2 a block is sent behind other bytes",
							step,
							`block ${sig} (made at step ${block.step} behind the ${block.process} process) is sent behind other bytes of ${source === undefined ? "history-head" : "rich"} row ${changedRow}: now ${nowIndex < 0 ? "gone" : (wires[nowIndex] ?? "").slice(0, 100)} | was ${(was ?? "").slice(0, 100)}`,
						);
					limits.push(limit);
					excused.push(`G2 ${limit}`);
					rejectedNow ??= sig;
				}
			}
			rejected = rejectedNow;
			if (rejectedNow) {
				// The provider rejects the request; the existing recovery arms in
				// the process that sent it.
				await active.reject(clock);
				events.push(
					`  provider rejects block ${rejectedNow} (a named exception)`,
				);
			}

			// BUST: a main pass that changes rows already sent reports it.
			if ((kind === "main" || kind === "fit") && prevServed) {
				const changed = prevServed.keys.find((key, index) => {
					if (!inputByKey.get(key)?.richText) return false;
					const now = outKeys.indexOf(key);
					return now < 0 || wires[now] !== prevServed?.wires[index];
				});
				if (changed && result.busted !== true) {
					const source = inputByKey.get(changed);
					const was = prevServed.wires[prevServed.keys.indexOf(changed)];
					const now = outKeys.indexOf(changed);
					const hostFormBefore =
						source !== undefined &&
						was === prevServed.found[prevServed.keys.indexOf(changed)];
					const limit = (
						Object.entries(BUST_LIMITS) as [
							PiRichTextStatedLimit,
							(pass: PassFacts, hostFormBefore: boolean) => boolean,
						][]
					).find(([, applies]) => applies(facts, hostFormBefore))?.[0];
					if (limit) {
						limits.push(limit);
						excused.push(`BUST ${limit}`);
					} else
						return fail(
							"BUST",
							step,
							`rows already sent changed but the pass reports no cache rewrite: ${changed} was ${was?.slice(0, 90)} now ${now < 0 ? "gone" : wires[now]?.slice(0, 90)}`,
						);
				}
			}
			if (kind !== "side") {
				prevServed = { keys: outKeys, wires, found, process: active.name };
				for (const [index, key] of outKeys.entries()) {
					const set = servedWires.get(key) ?? new Set<string>();
					set.add(wires[index] as string);
					servedWires.set(key, set);
				}
				for (const row of out)
					if (
						row.role === "user" &&
						droppedNow.has(row.timestamp as number) &&
						PLACEHOLDER.test(contentText(row))
					) {
						placeholderSent.add(row.timestamp as number);
						placeholderSentBy[active.name].add(row.timestamp as number);
					}
				if (!rejectedNow) answer(out, step, found);
			}
		}
	} finally {
		dateNow.mockRestore();
		if (secondOpen) await callSecond({ op: "close" });
		runCleanups();
		temp?.cleanup();
	}
	return {
		limits,
		excused,
		twoProcesses: secondOpen,
		requests,
		had,
		droppedRows,
		mark,
	};
}

// --- The runs --------------------------------------------------------------

/** Print one line for every failing seed, not only the shortest per assertion. */
const ALL = process.env.MC_RICH_SEQUENCES_ALL === "1";
/** Print every row of every request in a failing sequence. */
const TRACE = process.env.MC_RICH_SEQUENCES_TRACE === "1";
/** Requests per sequence. */
const LENGTH = 10;
// The committed run: a fixed set of seeds, under a minute: 40 consecutive
// seeds, plus seeds long runs found, kept as regressions (a resent stale copy:
// 13466, 43871; an id-less row recorded and later sent otherwise: 29767;
// drops first carried out by a pass that was not the next served main pass,
// excused as an open fault before the record of unserved saved changes
// existed: 8693, 14302, 30736, 50187; an ambiguous id-less drop: 8933; a
// process that resent its last good request, while the other process served:
// 2807, 5302, 30884, 41575, 50228; a busy-store resend of a copy behind which a
// failed pass's resend had sent a drop: 8520, 20985, 48636).
const COMMITTED_SEEDS = [
	...Array.from({ length: 40 }, (_, index) => index + 1),
	2807,
	5302,
	8520,
	8693,
	8933,
	13466,
	14302,
	20985,
	29767,
	30736,
	30884,
	41575,
	43871,
	48636,
	50187,
	50228,
];
const requested = Number(process.env.MC_RICH_SEQUENCES ?? 0);
const from = Number(process.env.MC_RICH_SEQUENCES_FROM ?? 1);
const listed = (process.env.MC_RICH_SEQUENCES_SEEDS ?? "")
	.split(",")
	.filter(Boolean)
	.map(Number);
const seeds =
	listed.length > 0
		? listed
		: requested > 0
			? Array.from({ length: requested }, (_, index) => from + index)
			: COMMITTED_SEEDS;

test(
	`generated rich-row sequences keep G1, G2, ACC and BUST on every request (${seeds.length} seeds)`,
	async () => {
		const shortest = new Map<string, Failure>();
		const limitCounts = new Map<string, number>();
		// Each excused break by assertion and key, and how many of them came
		// from a sequence in which a second process never served.
		const excusedCounts = new Map<string, { all: number; single: number }>();
		const triggers = new Map<string, { sequences: number; fired: number }>();
		let droppedRows = 0;
		let requests = 0;
		const mark = { owedAtEntry: 0, raised: 0, settled: 0, heads: 0 };
		for (const seed of seeds) {
			const outcome = await runSequence(seed, LENGTH);
			requests += outcome.requests;
			for (const key of Object.keys(mark) as (keyof typeof mark)[])
				mark[key] += outcome.mark[key];
			droppedRows += outcome.droppedRows;
			for (const limit of outcome.had) {
				const counts = triggers.get(limit) ?? { sequences: 0, fired: 0 };
				counts.sequences += 1;
				if (outcome.limits.includes(limit)) counts.fired += 1;
				triggers.set(limit, counts);
			}
			for (const limit of outcome.limits)
				limitCounts.set(limit, (limitCounts.get(limit) ?? 0) + 1);
			for (const key of outcome.excused ?? []) {
				const counts = excusedCounts.get(key) ?? { all: 0, single: 0 };
				counts.all += 1;
				if (!outcome.twoProcesses) counts.single += 1;
				excusedCounts.set(key, counts);
			}
			const failure = outcome.failure;
			if (!failure) continue;
			if (ALL)
				console.log(
					`FAILING seed ${failure.seed} step ${failure.step} ${failure.assertion} :: ${failure.detail.slice(0, 160)} :: ${failure.events.filter((event) => !event.startsWith("    ")).join(" / ")}`,
				);
			const key = failure.assertion;
			const best = shortest.get(key);
			if (!best || failure.events.length < best.events.length)
				shortest.set(key, failure);
		}
		const lines = [
			`sequences ${seeds.length} (seeds ${seeds[0]}..${seeds.at(-1)}), requests ${requests}`,
			`exceptions used: ${JSON.stringify(Object.fromEntries(limitCounts))}`,
			`excused breaks by assertion and key (all / single-process): ${JSON.stringify(Object.fromEntries([...excusedCounts].sort()))}`,
			`saved-change record (passes): owed at entry ${mark.owedAtEntry}, raised ${mark.raised}, settled ${mark.settled}, new history head ${mark.heads}`,
			`G1: dropped rows checked ${droppedRows} (every request, exceptions included), dropped text sent 0 unless listed below`,
			`exception triggers (sequences that generated the trigger / sequences in which the exception was needed): ${JSON.stringify(Object.fromEntries(triggers))}`,
			...[...shortest.entries()].flatMap(([key, failure]) => [
				`FAILED ${key}`,
				`  seed ${failure.seed}, step ${failure.step}: ${failure.detail}`,
				...failure.events.map((event) => `    ${event}`),
			]),
		];
		console.log(lines.join("\n"));
		expect([...shortest.keys()]).toEqual([]);
	},
	requested > 0 ? 24 * 3_600_000 : 300_000,
);

// The limits the generated test may excuse are exactly the stated limits and
// the resend refusal, and the architecture page carries each one's wording
// word for word. (Release notes are checked against the page when a release
// is cut; a test does not read a notes file by name.)
test("the generated test's exceptions, the limits table and the architecture page name the same limits", () => {
	expect([...SEQUENCE_TEST_LIMITS].sort()).toEqual(
		Object.keys(PI_RICH_TEXT_STATED_LIMITS).sort(),
	);
	expect(Object.keys(REPLAY_REFUSALS)).toEqual(
		Object.keys(PI_RICH_TEXT_RESEND_REFUSALS),
	);
	const root = join(import.meta.dir, "..", "..", "..");
	const page = readFileSync(join(root, "docs/architecture/pi.md"), "utf8");
	for (const { wording } of [
		...Object.values(PI_RICH_TEXT_STATED_LIMITS),
		...Object.values(PI_RICH_TEXT_RESEND_REFUSALS),
	])
		expect(page).toContain(wording);
});
