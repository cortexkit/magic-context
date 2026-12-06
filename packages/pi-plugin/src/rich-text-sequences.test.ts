import { afterEach, expect, spyOn, test } from "bun:test";
import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { freezePiContentDecision } from "@magic-context/core/features/magic-context/pi-content-decisions";
import * as settledStore from "@magic-context/core/features/magic-context/pi-rich-text-settled-at";
import {
	getTagsBySession,
	queuePendingOp,
} from "@magic-context/core/features/magic-context/storage";
import * as servedCheck from "@magic-context/core/hooks/magic-context/served-check";
import {
	fixture,
	type Message,
	opus,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import {
	contentText,
	flatRichText,
	hostText,
	hostView,
	type RichMessage as Rich,
} from "./__tests__/rich-text-host-view";
import {
	PI_RICH_TEXT_STATED_LIMITS,
	type PiRichTextStatedLimit,
} from "./__tests__/rich-text-stated-limits";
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
 * two id-less rows sharing one value), edits (tags, drops, caveman
 * compression, old-reminder strips), pass kinds (main, side, a served replay,
 * a pass that takes the signed-thinking fit retry), store outcomes for the
 * settle-time write and move (stored, failed, committed with a failed
 * confirmation read), restarts, a second warm process, another writer changing
 * a rich list during the pass, branch switches, a clock set back, and a
 * session begun under an older build (rows already sent in the host's form).
 * Time is a model clock (Date.now is replaced), so a seed always produces the
 * same sequence and the same result.
 *
 * On every request the handler returns it asserts, with the host's view of
 * each row (built from `richText` when present, else from `content`):
 *  G1  a row whose plain copy is a drop placeholder is sent as that placeholder,
 *      and no text of a dropped row is anywhere in the request;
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
 * The stated limits are named exceptions below, one predicate each. A G2
 * violation inside a limit is answered the way the provider answers it (a
 * binding rejection, which arms the existing recovery), and the next request
 * must not repeat it.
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
	| "pair";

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

/** One user row of a kind; `marker` is a text found in no other row. */
function userRow(
	kind: Kind,
	time: number,
	marker: string,
	long: boolean,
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
	}
}

// --- The host's view of a message ------------------------------------------

const flat = flatRichText;
const imageCount = (message: Message) =>
	Array.isArray(message.content)
		? (message.content as { type?: string }[]).filter(
				(part) => part?.type === "image",
			).length
		: 0;
/** One message as the host sends it, as a comparable string. */
function wire(message: Rich): string {
	if (message.role === "user")
		return JSON.stringify({
			role: "user",
			text: hostText(message),
			images: imageCount(message),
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
const PLACEHOLDER = /^(?:§\d+§ )*\[dropped §\d+§\]/;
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

/** A signed thinking block the provider produced, and what stood in front of it. */
interface Block {
	prefix: string[];
	/** The keys of the same messages (keysOf). */
	keys: string[];
	step: number;
	stamp: number;
	/** Stamped ahead of the clock (the clock was ahead when it was made). */
	ahead: boolean;
}

/** What the limits look at when a request breaks G2 or ACC. */
interface PassFacts {
	step: number;
	kind: PassKind;
	settledAt: number | undefined;
	lastRestart: number;
	mainSinceRestart: boolean;
	lastWarmSwitch: number;
	/** Whether a main pass was served between the last warm switch and this pass. */
	mainSinceWarmSwitch: boolean;
	pairs: ReadonlySet<number>;
	/** Rows another writer changed during some pass (the saved request may carry the change). */
	otherWriterTargets: ReadonlySet<number>;
}

/*
 * The stated limits, one predicate each, keyed by the one list of limits
 * (PI_RICH_TEXT_STATED_LIMITS). Each predicate names the limit's exact
 * trigger. `hostFormBefore` says that the row whose form changed was, in the
 * earlier request (the one that produced the block, or the last one sent),
 * sent exactly as Oh My Pi holds it. Not generated by the model, and so
 * without a predicate here: a session message split over two rows another
 * extension adds (the model adds no foreign rows), and the second clock limit
 * (a settle time later than the present), which only releases more thinking
 * and so breaks no assertion.
 */
const G2_LIMITS: Partial<
	Record<
		PiRichTextStatedLimit,
		(block: Block, pass: PassFacts, hostFormBefore: boolean) => boolean
	>
> = {
	// The record of the form in which each rich row was last sent, and the mark
	// that a request went out with rows unsettled, are kept in memory, so they
	// are lost with the process: the first main pass after a restart, and a
	// side pass before it, can keep a block produced behind a row in the host's
	// form when that row is now sent in another form.
	restart: (block, pass, hostFormBefore) =>
		hostFormBefore && pass.lastRestart > block.step && !pass.mainSinceRestart,
	// Another process that is already warm on the session never saw them.
	warmProcess: (block, pass, hostFormBefore) =>
		hostFormBefore &&
		pass.lastWarmSwitch > block.step &&
		!pass.mainSinceWarmSwitch,
	// A block stamped at or after the stored settle time although it was
	// produced before that time.
	clockAhead: (block, pass) =>
		block.ahead &&
		pass.settledAt !== undefined &&
		block.stamp >= pass.settledAt,
};
// The same in-memory records serve the cache report.
const BUST_LIMITS: Partial<
	Record<
		PiRichTextStatedLimit,
		(pass: PassFacts, hostFormBefore: boolean) => boolean
	>
> = {
	restart: (pass, hostFormBefore) =>
		hostFormBefore && pass.lastRestart >= 0 && !pass.mainSinceRestart,
	warmProcess: (pass, hostFormBefore) =>
		hostFormBefore && pass.lastWarmSwitch >= 0 && !pass.mainSinceWarmSwitch,
};
const ACC_LIMITS: Partial<
	Record<PiRichTextStatedLimit, (time: number, pass: PassFacts) => boolean>
> = {
	// Two id-less rows sharing one value, or a row another writer changed
	// after the pass began: the pass cannot tell which original it is, so it
	// leaves the row's rich text as it found it. Acceptance only: a drop is
	// asserted by G1 before this is asked, with no exception.
	notFound: (time, pass) =>
		pass.pairs.has(time) || pass.otherWriterTargets.has(time),
};

/** Every limit the generated test can excuse. */
const SEQUENCE_TEST_LIMITS = [
	...new Set([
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
	/** Limits excused, once per occurrence. */
	limits: string[];
	requests: number;
	/** The limit triggers this sequence generated (whether or not one fired). */
	had: Set<PiRichTextStatedLimit>;
	/** Dropped rows checked by G1. */
	droppedRows: number;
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
];

async function runSequence(seed: number, length: number): Promise<Outcome> {
	const random = rng(seed);
	const chance = (p: number) => random() < p;
	const pick = <T>(items: readonly T[]): T =>
		items[Math.floor(random() * items.length)] as T;
	let clock = 1_900_000_000_000;
	const dateNow = spyOn(Date, "now").mockImplementation(() => clock);
	const session = `rich-seq-${seed}`;
	const caveman = chance(0.4);
	const f = fixture(
		session,
		[],
		opus,
		{
			scheduler: { executeThresholdPercentage: 65 },
			...(caveman
				? { heuristics: { caveman: { enabled: true, minChars: 20 } } }
				: {}),
		},
		true,
	);
	const events: string[] = [`seed ${seed}${caveman ? ", caveman on" : ""}`];
	const limits: string[] = [];
	const had = new Set<PiRichTextStatedLimit>();
	let droppedRows = 0;
	const blocks = new Map<string, Block>();
	const pairs = new Set<number>();
	/** Every pair's timestamp, with or without entry ids. */
	const pairTimes = new Set<number>();
	const writerTargets = new Set<number>();
	const idless = new Set<number>();
	const markers = new Map<number, string>();
	let history: Rich[] = [];
	let prevServed: { keys: string[]; wires: string[] } | undefined;
	/** Every form in which a main request sent each message. */
	const servedWires = new Map<string, Set<string>>();
	let lastRestart = -1;
	let mainSinceRestart = true;
	let lastWarmSwitch = -1;
	let mainSinceWarmSwitch = true;
	let rejected: string | undefined;
	let executeNext = false;
	let fitDone = false;
	let toolResultNext = false;
	let aheadNext = false;
	let requests = 0;
	const fail = (assertion: string, step: number, detail: string): Outcome => ({
		failure: { assertion, seed, step, events: [...events], detail },
		limits,
		requests,
		had,
		droppedRows,
	});
	const settledAt = () =>
		settledStore.readPiRichTextRowsSettledAt(f.db, session);
	const addRow = (kind: Kind) => {
		const marker = `R${clock}~`;
		const rows = userRow(kind, clock, marker, caveman && chance(0.5));
		if (kind === "pair") {
			pairs.add(clock);
			had.add("notFound");
			pairTimes.add(clock);
		}
		if (kind === "pair" || kind === "idless") idless.add(clock);
		if (kind !== "pair" && kind !== "emptyFirst") markers.set(clock, marker);
		history.push(...rows);
		events.push(`row ${kind}`);
	};
	const answer = (out: Rich[], step: number) => {
		const stamp = aheadNext ? clock + 500_000 : clock + 500;
		const block: Block = {
			prefix: out.map(wire),
			keys: keysOf(out),
			step,
			stamp,
			ahead: aheadNext,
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
				const out = await f.pass(0, [...history]);
				events.push("an older build sent the rows above in the host's form");
				const keys = keysOf(out);
				prevServed = { keys, wires: out.map(wire) };
				for (const [index, key] of keys.entries())
					servedWires.set(key, new Set([wire(out[index] as Rich)]));
				answer(out, -1);
			} finally {
				older.mockRestore();
			}
			// The update to this build is a restart.
			f.restart();
			forgetPiRichTextSettleStateForTests(f.db);
		}
		for (let step = 0; step < length; step += 1) {
			clock += 1_000;
			const tags = () =>
				getTagsBySession(f.db, session).filter(
					(tag) => tag.type === "message" && tag.status === "active",
				);
			// Events before the pass.
			if (chance(0.2) && tags().length > 0) {
				const chosen = [pick(tags())];
				if (chance(0.3)) chosen.push(pick(tags()));
				for (const tag of chosen)
					queuePendingOp(f.db, session, tag.tagNumber, "drop");
				await f.flush();
				executeNext = true;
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
			// A restart between a flush and the pass that executes it loses the
			// flush's in-memory signal for every row alike (not a rich-row
			// question), so the model does not restart there.
			const processRoll = executeNext ? 1 : random();
			if (processRoll < 0.07) {
				f.restart();
				forgetPiRichTextSettleStateForTests(f.db);
				lastRestart = step;
				mainSinceRestart = false;
				events.push("restart");
				had.add("restart");
			} else if (processRoll < 0.14) {
				forgetPiRichTextSettleStateForTests(f.db);
				lastWarmSwitch = step;
				mainSinceWarmSwitch = false;
				events.push("a second warm process takes the next pass");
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
			if (chance(0.03)) {
				aheadNext = true;
				events.push("the clock is ahead when the next answer is made");
				had.add("clockAhead");
			}
			let kind: PassKind = toolResultNext
				? "fit"
				: pick(["main", "main", "main", "main", "side", "replay"] as const);
			toolResultNext = false;
			// Queued drops are executed by the main pass after the flush. A side
			// pass that executes them, or a pass that executes them and is then
			// refused, makes the next main pass replay them without a release or a
			// cache report, for every row alike; that is not a rich-row question.
			if (
				(kind === "side" || kind === "replay") &&
				(history.length === 0 || executeNext)
			)
				kind = "main";
			if (kind !== "side" && kind !== "fit") addRow(pick(ROW_KINDS));
			const richRows = history.filter(
				(row) => row.role === "user" && row.richText,
			);
			const otherWriterTarget =
				kind !== "side" && richRows.length > 0 && chance(0.08)
					? (pick(richRows).timestamp as number)
					: undefined;
			if (otherWriterTarget !== undefined) {
				writerTargets.add(otherWriterTarget);
				had.add("notFound");
				events.push(
					`another writer changes the rich list of row ${otherWriterTarget} during the pass`,
				);
			}
			const input =
				kind === "side" ? [...history, ...sideTurn(clock + 1)] : [...history];
			const percent = executeNext ? 90 : kind === "fit" ? 66 : 0;
			events.push(
				`${kind} pass${percent ? ` at ${percent}%` : ""}${store !== "stored" ? `, settle-time write ${store}` : ""}`,
			);
			const before = settledAt();
			const logsBefore = f.logs.length;
			const spies: { mockRestore: () => void }[] = [];
			if (store === "failed")
				spies.push(
					spyOn(
						settledStore,
						"recordPiRichTextRowsSettledAt",
					).mockImplementation(() => false),
					spyOn(settledStore, "movePiRichTextRowsSettledAt").mockImplementation(
						() => false,
					),
				);
			if (store === "unconfirmed") {
				const prepare = f.db.prepare.bind(f.db);
				let inserted = false;
				spies.push(
					spyOn(f.db, "prepare").mockImplementation(((sql: string) => {
						const stack = new Error().stack ?? "";
						const inWrite =
							stack.includes("recordPiRichTextRowsSettledAt") ||
							stack.includes("movePiRichTextRowsSettledAt");
						if (inWrite && sql.includes("INSERT INTO schema_migrations_meta"))
							inserted = true;
						else if (
							inWrite &&
							inserted &&
							sql.includes("SELECT value FROM schema_migrations_meta")
						) {
							inserted = false;
							return {
								get: () => {
									throw new Error("confirmation read failed after the write");
								},
							};
						}
						return prepare(sql);
					}) as never),
				);
			}
			let live: Rich | undefined;
			if (otherWriterTarget !== undefined) {
				const original = recovery.resolvePiBindingStripOrder;
				spies.push(
					spyOn(recovery, "resolvePiBindingStripOrder").mockImplementation(
						(args) => {
							if (live?.richText) live.richText = [...flat(live.richText), ""];
							return original(args);
						},
					),
				);
			}
			if (kind === "replay") f.failNextAfterPipeline();
			// Any pass can end in a served replay (the handler's own admission
			// replay as well as a failure): the model learns it from the call that
			// records it.
			const replays = spyOn(servedCheck, "noteServedReplay");
			spies.push(replays);
			let replayed = false;
			let out: Rich[] | undefined;
			try {
				out = await f.pass(percent, input, opus, undefined, {
					onBranch: (message) => !idless.has(message.timestamp as number),
					idOf: (message, index) => {
						if (message.timestamp === otherWriterTarget) live = message;
						// The two rows of a pair share a timestamp; once the host gives
						// them entry ids they are told apart by place.
						return pairTimes.has(message.timestamp as number)
							? `entry-${String(message.timestamp)}-${index}`
							: `entry-${String(message.timestamp)}`;
					},
				});
			} catch (error) {
				events.push(
					`  refused: ${error instanceof Error ? error.message : String(error)}`,
				);
			} finally {
				if (replays.mock.calls.length > 0) {
					if (kind !== "replay") events.push("  the handler served a replay");
					if (kind !== "side") kind = "replay";
					replayed = true;
				}
				for (const spy of spies) spy.mockRestore();
			}
			executeNext = false;
			const settledAfter = settledAt();
			// Whether a main pass ran between the last restart and this pass.
			const mainBefore = mainSinceRestart;
			const mainSinceSwitch = mainSinceWarmSwitch;
			if (!out) continue;
			if (kind !== "side") {
				mainSinceRestart = true;
				mainSinceWarmSwitch = true;
			}
			requests += 1;
			const facts: PassFacts = {
				step,
				kind,
				settledAt: settledAfter,
				lastRestart,
				mainSinceRestart: mainBefore,
				lastWarmSwitch,
				mainSinceWarmSwitch: mainSinceSwitch,
				pairs,
				otherWriterTargets: writerTargets,
			};
			const settles =
				before !== undefined || (kind !== "side" && store === "stored");
			const inputKeys = keysOf(input);
			const inputByKey = new Map(
				inputKeys.map((key, index) => [key, input[index] as Rich]),
			);
			const outKeys = keysOf(out);

			// G1: a dropped row is sent as its placeholder, and none of its text
			// is anywhere in the request.
			for (const [index, row] of out.entries()) {
				if (row.role !== "user") continue;
				const plain = contentText(row);
				if (!PLACEHOLDER.test(plain)) continue;
				droppedRows += 1;
				if (hostText(row) !== plain)
					return fail(
						"G1 a dropped row's rich copy is sent",
						step,
						`row ${outKeys[index]} is dropped in its plain copy but the host sends ${JSON.stringify(hostText(row).slice(0, 80))}`,
					);
				const marker = markers.get(row.timestamp as number);
				const holder = marker
					? out.find((message) => wire(message).includes(marker))
					: undefined;
				if (marker && holder)
					return fail(
						"G1 a dropped row's text is elsewhere in the request",
						step,
						`the text of dropped row ${outKeys[index]} is still sent in ${String(holder.role)} ${String(holder.timestamp)}`,
					);
			}

			// ACC: a request the check accepts sends what the plugin prepared.
			let accepted = false;
			try {
				accepted = (await f.check(hostView(out))) !== undefined;
			} catch {
				accepted = false;
			}
			events.push(`  sent; request check ${accepted ? "accepts" : "stops"}`);
			if (TRACE) {
				const last = f.results.at(-1) as Record<string, unknown> | undefined;
				events.push(
					`    T before ${String(before)} after ${String(settledAfter)} mark ${String(settleTime.piRichTextReplayMarked(f.db, session))} busted ${String(last?.bustedThisPass)} rewritten ${String(last?.signedPrefixRewritten)} strictKept ${String(last?.strictThinkingKept)} frozen ${[...recovery.frozenBindingEntryIds(f.db, session)].join(",")} logs ${f.logs.slice(logsBefore).join(" | ").slice(0, 400)}`,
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
					if (replayed) {
						const same = servedWires
							.get(outKeys[index] as string)
							?.has(wire(row));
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
					const inFront = outKeys.slice(0, index);
					const changedRow = block.keys.find((key, position) => {
						if (!key.startsWith("user:") || !inputByKey.get(key)?.richText)
							return false;
						const now = inFront.indexOf(key);
						return now < 0 || wire(out[now] as Rich) !== block.prefix[position];
					});
					if (changedRow === undefined) continue;
					const source = inputByKey.get(changedRow);
					const hostFormBefore =
						source !== undefined &&
						block.prefix[block.keys.indexOf(changedRow)] === wire(source);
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
					if (!limit) {
						const now = inFront.indexOf(changedRow);
						return fail(
							"G2 a block is sent behind other bytes",
							step,
							`block ${sig} (made at step ${block.step}) is sent behind another form of rich row ${changedRow}: now ${now < 0 ? "gone" : wire(out[now] as Rich).slice(0, 100)} | was ${(block.prefix[block.keys.indexOf(changedRow)] ?? "").slice(0, 100)}`,
						);
					}
					limits.push(limit);
					rejectedNow ??= sig;
				}
			}
			rejected = rejectedNow;
			if (rejectedNow) {
				// The provider rejects the request; the existing recovery arms.
				recovery.handlePiProviderFailure({
					db: f.db,
					sessionId: session,
					message: bindingRejection,
				});
				events.push(`  provider rejects block ${rejectedNow} (a stated limit)`);
			}

			// BUST: a main pass that changes rows already sent reports it.
			if ((kind === "main" || kind === "fit") && prevServed) {
				const wires = out.map(wire);
				const changed = prevServed.keys.find((key, index) => {
					if (!inputByKey.get(key)?.richText) return false;
					const now = outKeys.indexOf(key);
					return now < 0 || wires[now] !== prevServed?.wires[index];
				});
				const busted = (
					f.results.at(-1) as { bustedThisPass?: boolean } | undefined
				)?.bustedThisPass;
				if (changed && busted !== true) {
					const source = inputByKey.get(changed);
					const hostFormBefore =
						source !== undefined &&
						prevServed.wires[prevServed.keys.indexOf(changed)] === wire(source);
					const limit = (
						Object.entries(BUST_LIMITS) as [
							PiRichTextStatedLimit,
							(pass: PassFacts, hostFormBefore: boolean) => boolean,
						][]
					).find(([, applies]) => applies(facts, hostFormBefore))?.[0];
					if (limit) limits.push(limit);
					else {
						const index = prevServed.keys.indexOf(changed);
						const now = outKeys.indexOf(changed);
						return fail(
							"BUST",
							step,
							`rows already sent changed but the pass reports no cache rewrite: ${changed} was ${prevServed.wires[index]?.slice(0, 90)} now ${now < 0 ? "gone" : wires[now]?.slice(0, 90)}`,
						);
					}
				}
			}
			if (kind !== "side") {
				prevServed = { keys: outKeys, wires: out.map(wire) };
				for (const [index, key] of outKeys.entries()) {
					const set = servedWires.get(key) ?? new Set<string>();
					set.add(wire(out[index] as Rich));
					servedWires.set(key, set);
				}
				if (!rejectedNow) answer(out, step);
			}
		}
	} finally {
		dateNow.mockRestore();
		runCleanups();
	}
	return { limits, requests, had, droppedRows };
}

// --- The runs --------------------------------------------------------------

/** Print one line for every failing seed, not only the shortest per assertion. */
const ALL = process.env.MC_RICH_SEQUENCES_ALL === "1";
/** Print every row of every request in a failing sequence. */
const TRACE = process.env.MC_RICH_SEQUENCES_TRACE === "1";
/** Requests per sequence. */
const LENGTH = 10;
// The committed run: a fixed set of seeds, under a minute.
// 40 consecutive seeds, plus seeds a long run found, kept as regressions:
// 6010 and 9149 (a drop, then a replay, then main passes that keep the
// resent row's bytes, then a side pass that tags that row).
const COMMITTED_SEEDS = [
	...Array.from({ length: 40 }, (_, index) => index + 1),
	6010,
	9149,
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
		const triggers = new Map<string, { sequences: number; fired: number }>();
		let droppedRows = 0;
		let requests = 0;
		for (const seed of seeds) {
			const outcome = await runSequence(seed, LENGTH);
			requests += outcome.requests;
			droppedRows += outcome.droppedRows;
			for (const limit of outcome.had) {
				const counts = triggers.get(limit) ?? { sequences: 0, fired: 0 };
				counts.sequences += 1;
				if (outcome.limits.includes(limit)) counts.fired += 1;
				triggers.set(limit, counts);
			}
			for (const limit of outcome.limits)
				limitCounts.set(limit, (limitCounts.get(limit) ?? 0) + 1);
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
			`limits reached: ${JSON.stringify(Object.fromEntries(limitCounts))}`,
			`G1: dropped rows checked ${droppedRows} (every request, limits included), dropped text sent 0 unless listed below`,
			`limit triggers (sequences that generated the trigger / sequences in which the limit was needed): ${JSON.stringify(Object.fromEntries(triggers))}`,
			...[...shortest.entries()].flatMap(([key, failure]) => [
				`FAILED ${key}`,
				`  seed ${failure.seed}, step ${failure.step}: ${failure.detail}`,
				...failure.events.map((event) => `    ${event}`),
			]),
		];
		console.log(lines.join("\n"));
		expect([...shortest.keys()]).toEqual([]);
	},
	requested > 0 ? 24 * 3_600_000 : 120_000,
);

// The limits the generated test may excuse are exactly the stated limits,
// and the architecture page and the release notes carry each one's wording.
test("the generated test's exceptions, the limits table and the release notes name the same limits", () => {
	expect([...SEQUENCE_TEST_LIMITS].sort()).toEqual(
		Object.keys(PI_RICH_TEXT_STATED_LIMITS).sort(),
	);
	const root = join(import.meta.dir, "..", "..", "..");
	const page = readFileSync(join(root, "docs/architecture/pi.md"), "utf8");
	const notesDir = join(root, ".cortexkit/release-notes");
	const notes = readdirSync(notesDir)
		.filter((name) => name.endsWith(".md"))
		.map((name) => readFileSync(join(notesDir, name), "utf8"))
		.filter((text) =>
			text.includes(PI_RICH_TEXT_STATED_LIMITS.restart.wording),
		);
	expect(notes.length).toBeGreaterThan(0);
	for (const { wording } of Object.values(PI_RICH_TEXT_STATED_LIMITS)) {
		expect(page).toContain(wording);
		for (const text of notes) expect(text).toContain(wording);
	}
});
