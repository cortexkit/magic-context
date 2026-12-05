import {
	readPiRichTextRowsSettledAt,
	recordPiRichTextRowsSettledAt,
} from "@magic-context/core/features/magic-context/pi-rich-text-settled-at";
import type { TagEntry } from "@magic-context/core/features/magic-context/types";
import { stripTagPrefix } from "@magic-context/core/hooks/magic-context/tag-content-primitives";
import { TEMPORAL_MARKER_REPLAY_PATTERN } from "@magic-context/core/hooks/magic-context/temporal-awareness";
import type { Database } from "@magic-context/core/shared/sqlite";
import {
	asRecord,
	flattenPiRichText,
	markPiRichTextListKept,
	piPlainRichTextRendering,
	piRichTextKeepsList,
	piRichTextRendersAtom,
	piUserRowFromRichText,
} from "./rich-text-parts-pi";

/*
 * Oh My Pi 19.4.2 and later can store a user message with a second field,
 * `richText`: a list of strings and "atoms" (a mention, a skill token, an image
 * reference, a wrapped paste, a secret mention, a model mention). `content`
 * holds a plain copy of it. Whenever `richText` is present, the host builds the
 * row it sends to the model from `richText` and ignores the text of `content`
 * (it keeps only the images of `content`). Magic Context edits `content`
 * (tags, drops, compression, reminder strips, time markers, hints, nudges), so
 * on such a message none of those edits would reach the model. One step at the
 * end of the context pass settles every such message:
 *
 * - A list of plain parts only (parts whose model text equals their plain copy)
 *   loses the field when the message's `content`, as the host handed it over,
 *   was exactly the list's rendering. `content` is then what the host would
 *   have sent, plus Magic Context's edits, and the host falls back to it. A
 *   plain list whose `content` differed is kept and edited like the next case,
 *   so the user's text to the model never changes silently.
 * - A list with a rendered atom (one the host turns into something else for the
 *   model: an image or video reference, a paste, a secret, a model mention bound
 *   to an agent, or a kind this code does not know) keeps the field, because
 *   deleting it would change what the model sees for the atom. Text the plugin
 *   put in front of the original text goes in front of the list as a string,
 *   text it put behind goes behind it, and a dropped message loses the field so
 *   the drop placeholder in `content` is sent as its text (an image attached to
 *   it stays until the old-image lane removes it). Edits inside such a
 *   message's text are not made at all (see withoutRichTextRenderedTargets).
 *
 * Read from pi-wire src/rich-text.ts and pi-coding-agent src/atoms/format.ts
 * and src/session/messages.ts, identical in 19.4.2, 19.4.3 and 19.4.4.
 */

/**
 * The targets an edit inside a message's text may change, without the text
 * targets of user messages whose list the settle step keeps (one holding a
 * rendered atom, or one whose content was not the list's rendering): the host
 * renders such a message's body from the list, so compression and reminder
 * strips leave it alone (the settle step can only carry additions in front
 * and behind into the list). Tool output folded into the same transcript
 * message keeps its targets. Returns `targets` itself when no message is
 * affected.
 */
export function withoutRichTextRenderedTargets<
	T extends { message?: { info?: { id?: string } } },
>(
	targets: Map<number, T>,
	tags: readonly Pick<TagEntry, "tagNumber" | "type">[],
	messages: readonly unknown[],
	resolveId: (message: unknown, index: number) => string | undefined,
): Map<number, T> {
	let rendered: Set<string> | undefined;
	for (let index = 0; index < messages.length; index += 1) {
		if (!piRichTextKeepsList(messages[index])) continue;
		const id = resolveId(messages[index], index);
		if (!id) continue;
		rendered ??= new Set();
		rendered.add(id);
	}
	if (!rendered) return targets;
	const skipped = new Set<number>();
	for (const tag of tags) {
		if (tag.type !== "message") continue;
		const id = targets.get(tag.tagNumber)?.message?.info?.id;
		if (id && rendered.has(id)) skipped.add(tag.tagNumber);
	}
	if (skipped.size === 0) return targets;
	return new Map([...targets].filter(([number]) => !skipped.has(number)));
}

interface PiRichTextOriginal {
	/** The text parts of `content` as the host handed it over. */
	texts: string[] | undefined;
	richTextJson: string;
}

/**
 * The user messages carrying `richText` as the host handed them over, before
 * any stage of the pass edited them: keyed by host entry id, and by the
 * `richText` value itself for a message the host has not given an id yet (the
 * plugin never edits that value, and its copies of a message keep it).
 */
export interface PiRichTextRowsSnapshot {
	byEntryId: Map<string, PiRichTextOriginal>;
	byValue: Map<unknown, PiRichTextOriginal>;
	/**
	 * Plain lists whose rendering is not the message's `content` text (lengths
	 * only). Such a list is kept and edited like one with a rendered atom.
	 */
	plainMismatches: { content: number; rendering: number }[];
}

function textParts(content: unknown): string[] | undefined {
	if (typeof content === "string") return [content];
	if (!Array.isArray(content)) return undefined;
	return content.flatMap((part) => {
		const block = asRecord(part);
		return block?.type === "text" && typeof block.text === "string"
			? [block.text]
			: [];
	});
}

/** Undefined when no message carries `richText`: nothing is recorded then. */
export function snapshotPiRichTextRows(
	messages: readonly unknown[],
	entryIds: readonly (string | null | undefined)[],
): PiRichTextRowsSnapshot | undefined {
	let snapshot: PiRichTextRowsSnapshot | undefined;
	for (let index = 0; index < messages.length; index += 1) {
		const message = messages[index];
		if (!piUserRowFromRichText(message)) continue;
		snapshot ??= {
			byEntryId: new Map(),
			byValue: new Map(),
			plainMismatches: [],
		};
		const source = asRecord(message) as Record<string, unknown>;
		const texts = textParts(source.content);
		const original: PiRichTextOriginal = {
			texts,
			richTextJson: JSON.stringify(source.richText),
		};
		if (
			!piRichTextRendersAtom(message) &&
			flattenPiRichText(source.richText).length > 0
		) {
			// The field may be deleted only when `content` is exactly what the host
			// renders from the list: one text part equal to the plain rendering.
			const rendering = piPlainRichTextRendering(source.richText) ?? "";
			if (texts?.length !== 1 || texts[0] !== rendering) {
				markPiRichTextListKept(source);
				snapshot.plainMismatches.push({
					content: (texts ?? []).join("").length,
					rendering: rendering.length,
				});
			}
		}
		const id = entryIds[index];
		if (id) snapshot.byEntryId.set(id, original);
		if (typeof source.richText === "object")
			snapshot.byValue.set(source.richText, original);
	}
	return snapshot;
}

const DROP_PLACEHOLDER = /^\[dropped §\d+§\]/;

/**
 * Where the original text may start in the current first text: after any
 * leading run of tag notation (the plugin's tag label, possibly followed by
 * notation the user typed), each optionally followed by a time marker. The tag
 * label and the time marker are the two additions the plugin puts in front of
 * a message's text, in that order.
 */
function frontSplits(current: string): number[] {
	const afterTags = current.length - stripTagPrefix(current).length;
	const splits: number[] = [];
	for (let split = 0; split <= afterTags; split += 1) {
		if (split > 0 && stripTagPrefix(current.slice(0, split)) !== "") continue;
		splits.push(split);
		const marker = TEMPORAL_MARKER_REPLAY_PATTERN.exec(current.slice(split));
		if (marker) splits.push(split + marker[0].length);
	}
	return splits.sort((left, right) => left - right);
}

type Settled =
	| { kind: "unchanged" }
	| { kind: "drop" }
	| { kind: "list"; front: string; back: string }
	| { kind: "inner" };

function settleRendered(
	content: unknown,
	original: readonly string[],
): Settled {
	const texts = textParts(content);
	if (!texts || texts.length === 0 || original.length === 0)
		return { kind: "inner" };
	const [first, ...rest] = texts;
	const splits = frontSplits(first);
	// Text parts after the first that the host handed over must be unchanged;
	// parts beyond them were added by the pass and go behind the list.
	const kept = original.slice(1);
	const laterUnchanged =
		rest.length >= kept.length &&
		kept.every((text, index) => rest[index] === text);
	// The largest split wins, so text the user typed that looks like a tag stays
	// part of the original when the plugin's own label sits in front of it.
	for (const split of [...splits].reverse()) {
		if (!laterUnchanged || !first.startsWith(original[0], split)) continue;
		const front = first.slice(0, split);
		// A text part the pass added after the first one is its own block on the
		// `content` path; in the list it follows a line break, so it does not run
		// into the user's last word.
		const back =
			first.slice(split + original[0].length) +
			rest
				.slice(kept.length)
				.map((text) => `\n${text}`)
				.join("");
		return front || back
			? { kind: "list", front, back }
			: { kind: "unchanged" };
	}
	if (splits.some((split) => DROP_PLACEHOLDER.test(first.slice(split))))
		return { kind: "drop" };
	return { kind: "inner" };
}

/**
 * Settle every user message the pass returns that carries `richText`. Messages
 * are edited in place so the maps the pass keeps by message object still find
 * them. `report` is called for a message whose list is kept and whose text the
 * pass changed inside, or whose original is unknown: its list is left as the
 * host made it, so it behaves as before this step existed.
 */
export function settlePiRichTextRows(args: {
	messages: readonly unknown[];
	entryIds: readonly (string | null | undefined)[];
	snapshot: PiRichTextRowsSnapshot;
	report: (reason: string) => void;
}): { deleted: number; listed: number; left: number } {
	const result = { deleted: 0, listed: 0, left: 0 };
	for (let index = 0; index < args.messages.length; index += 1) {
		const message = args.messages[index];
		if (!piUserRowFromRichText(message)) continue;
		const source = asRecord(message) as Record<string, unknown>;
		const richText = source.richText;
		const id = args.entryIds[index];
		const original =
			(id ? args.snapshot.byEntryId.get(id) : undefined) ??
			args.snapshot.byValue.get(richText);
		// A list that is not the host's own any more was settled before (a saved
		// request this pass restored), so it is served as saved.
		if (original && original.richTextJson !== JSON.stringify(richText))
			continue;
		if (!original?.texts) {
			result.left += 1;
			args.report("the message's original is unknown");
			continue;
		}
		// An empty list would make the host send no row at all, so it is
		// deleted whatever `content` holds: never an empty list.
		const empty = flattenPiRichText(richText).length === 0;
		if (
			empty ||
			(original.texts.length === 1 &&
				original.texts[0] === piPlainRichTextRendering(richText))
		) {
			// The host builds the row from this field and ignores the text of
			// `content`. Here `content` was exactly the list's rendering (a list
			// with a rendered atom has none), so with the field gone the host sends
			// `content`, the pass's edits included.
			delete source.richText;
			result.deleted += 1;
			continue;
		}
		const settled = settleRendered(source.content, original.texts);
		if (settled.kind === "unchanged") continue;
		if (settled.kind === "drop") {
			// A dropped message's text is the placeholder in `content`; its images
			// stay there until the old-image lane removes them.
			delete source.richText;
			result.deleted += 1;
			continue;
		}
		if (settled.kind === "inner") {
			result.left += 1;
			args.report("its text was changed inside");
			continue;
		}
		// The list is kept (an atom the host renders, or `content` that was not
		// the list's rendering); the plugin's additions go around it.
		source.richText = [
			...(settled.front ? [settled.front] : []),
			...(Array.isArray(richText) ? richText : [richText]),
			...(settled.back ? [settled.back] : []),
		];
		result.listed += 1;
	}
	return result;
}

/*
 * Release of kept signed thinking behind rich rows sent in the host's form.
 *
 * Builds before the settle step sent a rich row as the host built it (no tag,
 * dropped text still present). The first pass that settles such a row changes
 * bytes in front of every signed thinking block produced after it, and on a
 * prefix-bound model those blocks are bound to the bytes before them. The
 * moment of the first pass that settled a rich row for the session (T, stored
 * per session by pi-rich-text-settled-at.ts) separates the two kinds of
 * thinking: a block in an assistant message stamped before T was produced
 * while the rows were still sent in the host's form, one stamped at or after T
 * after they were already sent settled. Evaluated on every pass, on whatever
 * branch the pass sees, so a branch reached later releases on its own first
 * pass; after the release the lane's persisted strip removes those blocks for
 * that branch and the condition is false from then on.
 *
 * Assumptions, each failing toward releasing:
 * - Assistant messages carry the host's `timestamp` (milliseconds, set when the
 *   message is created; Pi and Oh My Pi 18.2.6 to 19.4.4). A message without a
 *   number there counts as earlier than T.
 * - The host and the plugin run in one process and share its clock. If that
 *   clock is set back, a block made before T but stamped later is kept (the
 *   provider's rejection of that request then arms the thinking-binding
 *   recovery, which releases it on the next pass), and a T later than the
 *   present releases new thinking on each pass until the stamps pass T.
 * - Any rich user row at the start of a pass counts as one the pass settles.
 *   When the pass adds nothing to it (tagging off) the release is not needed;
 *   it then costs one cache rewrite on that branch.
 */
function carriesThinking(message: unknown): boolean {
	const source = asRecord(message);
	return (
		source?.role === "assistant" &&
		Array.isArray(source.content) &&
		source.content.some((part) => {
			const type = asRecord(part)?.type;
			return type === "thinking" || type === "redacted_thinking";
		})
	);
}

/**
 * True when a rich user row stands in front of kept signed thinking (not
 * stripped by a persisted decision, `stripped` holds those entry ids) in an
 * assistant message stamped before `settledAt`, or when nothing is stored yet.
 */
export function piRichTextRowsNeedRelease(args: {
	messages: readonly unknown[];
	entryIds: readonly (string | null | undefined)[];
	stripped: ReadonlySet<string>;
	settledAt: number | undefined;
}): boolean {
	let rich = false;
	for (let index = 0; index < args.messages.length; index += 1) {
		const message = args.messages[index];
		if (piUserRowFromRichText(message)) {
			rich = true;
			continue;
		}
		if (!rich || !carriesThinking(message)) continue;
		const entryId = args.entryIds[index];
		if (entryId && args.stripped.has(entryId)) continue;
		const stamp = asRecord(message)?.timestamp;
		// Kept only when T is stored and the stamp is a number at or after it.
		// Without T every stamp releases, positive infinity included.
		const keptAfterT =
			args.settledAt !== undefined &&
			typeof stamp === "number" &&
			stamp >= args.settledAt;
		if (!keptAfterT) return true;
	}
	return false;
}

// T per database and session, so a rich session reads its key once. Only a
// stored value is kept; an absent one is read again until it is written.
const settledAtCache = new WeakMap<Database, Map<string, number>>();

export function piRichTextRowsSettledAt(
	db: Database,
	sessionId: string,
): number | undefined {
	const known = settledAtCache.get(db)?.get(sessionId);
	if (known !== undefined) return known;
	const stored = readPiRichTextRowsSettledAt(db, sessionId);
	if (stored !== undefined) {
		let sessions = settledAtCache.get(db);
		if (!sessions) {
			sessions = new Map();
			settledAtCache.set(db, sessions);
		}
		sessions.set(sessionId, stored);
	}
	return stored;
}

/** Writes T once, after a pass that settled a rich row was served. */
export function recordPiRichTextRowsSettledTime(
	db: Database,
	sessionId: string,
	time: number,
): boolean {
	if (piRichTextRowsSettledAt(db, sessionId) !== undefined) return true;
	if (!recordPiRichTextRowsSettledAt(db, sessionId, time)) return false;
	return piRichTextRowsSettledAt(db, sessionId) !== undefined;
}

// Sessions that already logged a rich row left as the host made it: the line
// is written once per session, not on every pass.
const reportedSessions = new Set<string>();

/** The log line for a rich row the step left alone, the first time per session. */
export function piRichTextRowLeftLine(
	sessionId: string,
	reason: string,
): string | undefined {
	if (reportedSessions.has(sessionId)) return undefined;
	reportedSessions.add(sessionId);
	return `rich text rows: a user message with an atom the host renders was left as the host made it (${reason}); Magic Context's edits to it do not reach the model`;
}

// Sessions that already logged a plain list whose content was not its
// rendering: once per session.
const mismatchReportedSessions = new Set<string>();

/** The log line for plain lists kept because `content` differed, once per session. */
export function piRichTextPlainMismatchLine(
	sessionId: string,
	mismatches: readonly { content: number; rendering: number }[],
): string | undefined {
	if (mismatches.length === 0 || mismatchReportedSessions.has(sessionId))
		return undefined;
	mismatchReportedSessions.add(sessionId);
	const lengths = mismatches
		.slice(0, 5)
		.map(
			({ content, rendering }) => `content=${content} rendering=${rendering}`,
		)
		.join(", ");
	return `rich text rows: ${mismatches.length} plain rich-text user message(s) whose content differed from the list's rendering kept their list (${lengths})`;
}
