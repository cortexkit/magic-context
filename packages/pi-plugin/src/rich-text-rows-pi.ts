import type { TagEntry } from "@magic-context/core/features/magic-context/types";
import { stripTagPrefix } from "@magic-context/core/hooks/magic-context/tag-content-primitives";
import { TEMPORAL_MARKER_REPLAY_PATTERN } from "@magic-context/core/hooks/magic-context/temporal-awareness";
import {
	asRecord,
	flattenPiRichText,
	piPlainRichTextRendering,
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
 * rendered atom, or one whose content was not the list's rendering) or whose
 * row the pass leaves alone: the host renders such a message's body from the
 * list, so compression and reminder strips leave it alone (the settle step can
 * only carry additions in front and behind into the list). Whether a list is
 * kept was decided once, at the start of the pass, in `snapshot`, and is read
 * from there for every copy of the message (see piRichTextRowKept). Tool
 * output folded into the same transcript message keeps its targets. Returns
 * `targets` itself when no message is affected.
 */
export function withoutRichTextRenderedTargets<
	T extends { message?: { info?: { id?: string } } },
>(
	targets: Map<number, T>,
	tags: readonly Pick<TagEntry, "tagNumber" | "type">[],
	messages: readonly unknown[],
	resolveId: (message: unknown, index: number) => string | undefined,
	snapshot: PiRichTextRowsSnapshot | undefined,
): Map<number, T> {
	let rendered: Set<string> | undefined;
	for (let index = 0; index < messages.length; index += 1) {
		if (!piUserRowFromRichText(messages[index])) continue;
		const id = resolveId(messages[index], index);
		if (!id || !piRichTextRowKept(snapshot, messages[index], id)) continue;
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
	/** The row's own value: its `timestamp` and `richText` (piRichTextValueKey). */
	valueKey: string;
	/**
	 * The settle step keeps this row's list and puts the pass's additions around
	 * it (a rendered atom, or `content` that was not the list's rendering);
	 * edits inside the row's text are not made.
	 */
	kept: boolean;
}

/**
 * The user messages carrying `richText` as the host handed them over, before
 * any stage of the pass edited them. Read by host entry id. A row the pass
 * cannot give an entry id (no branch projection, a message the id lanes left
 * unresolved, a row another extension added) is read by its own value instead:
 * no stage writes a user message's `timestamp` or `richText` before the settle
 * step, so the value survives every copy the pass makes of its messages (the
 * fit retries' deep copies, a request rebuilt from the saved one). Answers are
 * never kept on a message object, which a copy would lose.
 */
export interface PiRichTextRowsSnapshot {
	byEntryId: Map<string, PiRichTextOriginal>;
	/** Null where two rows share one value but differ: neither can be told apart. */
	byValue: Map<string, PiRichTextOriginal | null>;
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

function piRichTextValueKey(source: Record<string, unknown>): string {
	return JSON.stringify([source.timestamp ?? null, source.richText ?? null]);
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
		const empty = flattenPiRichText(source.richText).length === 0;
		let kept = !empty && piRichTextRendersAtom(message);
		if (!empty && !kept) {
			// The field may be deleted only when `content` is exactly what the host
			// renders from the list: one text part equal to the plain rendering.
			const rendering = piPlainRichTextRendering(source.richText) ?? "";
			if (texts?.length !== 1 || texts[0] !== rendering) {
				kept = true;
				snapshot.plainMismatches.push({
					content: (texts ?? []).join("").length,
					rendering: rendering.length,
				});
			}
		}
		const original: PiRichTextOriginal = {
			texts,
			richTextJson: JSON.stringify(source.richText),
			valueKey: piRichTextValueKey(source),
			kept,
		};
		const id = entryIds[index];
		if (id) snapshot.byEntryId.set(id, original);
		const same = snapshot.byValue.get(original.valueKey);
		snapshot.byValue.set(
			original.valueKey,
			same === undefined ||
				(same !== null &&
					same.kept === kept &&
					JSON.stringify(same.texts) === JSON.stringify(texts))
				? original
				: null,
		);
	}
	return snapshot;
}

/** Why the settle step leaves a rich row as the host made it. */
export const PI_RICH_TEXT_LEFT_REASONS = {
	sharedValue:
		"two rows without an entry id share one timestamp and rich text but differ",
	unknown: "the row was not among the messages the pass began with",
	inner: "its text was changed inside",
} as const;

type PiRichTextLookup =
	| { kind: "original"; original: PiRichTextOriginal }
	// A list that is not the host's own any more was settled before (a saved
	// request this pass restored), so it is served as saved.
	| { kind: "saved" }
	| { kind: "left"; reason: string };

function lookupPiRichTextRow(
	snapshot: PiRichTextRowsSnapshot,
	source: Record<string, unknown>,
	entryId: string | null | undefined,
): PiRichTextLookup {
	const key = piRichTextValueKey(source);
	const byId = entryId ? snapshot.byEntryId.get(entryId) : undefined;
	// The id names the row only when the row still has that row's value: a
	// shifted array cannot give one row another's answer.
	if (byId && byId.valueKey === key)
		return { kind: "original", original: byId };
	const byValue = snapshot.byValue.get(key);
	if (byValue) return { kind: "original", original: byValue };
	if (byId && byId.richTextJson !== JSON.stringify(source.richText))
		return { kind: "saved" };
	return {
		kind: "left",
		reason:
			byValue === null
				? PI_RICH_TEXT_LEFT_REASONS.sharedValue
				: PI_RICH_TEXT_LEFT_REASONS.unknown,
	};
}

/**
 * The one answer to "does the pass leave the text of this rich user row
 * alone": true for a list the settle step keeps (decided at the start of the
 * pass) and for a row it cannot find in `snapshot`, which it leaves wholly as
 * the host made it. `entryId` is the row's host entry id when the caller has
 * one; any other id simply misses and the row's own value is read.
 */
export function piRichTextRowKept(
	snapshot: PiRichTextRowsSnapshot | undefined,
	message: unknown,
	entryId: string | null | undefined,
): boolean {
	if (!piUserRowFromRichText(message)) return false;
	if (!snapshot) return true;
	const found = lookupPiRichTextRow(
		snapshot,
		asRecord(message) as Record<string, unknown>,
		entryId,
	);
	return found.kind !== "original" || found.original.kept;
}

const DROP_PLACEHOLDER = /^\[dropped §(\d+)§\]$/;
const TAG_LABEL = /^§(\d+)§ /;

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
	return { kind: "inner" };
}

/**
 * The row a dropped message is sent as: Magic Context replaced its text with
 * the drop placeholder in `content`, so its rich copy, which the host would
 * build the row from, still holds the dropped text. A row is dropped when its
 * plain copy (its first text part), after the plugin's tag label and time
 * marker, is exactly the placeholder for that row's own tag number. The plain
 * copy is what the plugin itself wrote when it applied the drop, so it is the
 * plugin's own record of the fact; the rich list's text is never consulted
 * (the person's own text may quote a placeholder). The row's own number is
 * its tag label's number when it carries one, else one of `ownTags` (the
 * store's message tags for the row) when the caller knows them; with neither,
 * an exact placeholder counts as the drop. No snapshot is read, so no lookup
 * can stand in the way.
 */
function piRichTextRowDropped(
	source: Record<string, unknown>,
	ownTags: ReadonlySet<number> | undefined,
): boolean {
	const first = textParts(source.content)?.[0];
	if (first === undefined) return false;
	const label = TAG_LABEL.exec(first)?.[1];
	return frontSplits(first).some((split) => {
		const number = DROP_PLACEHOLDER.exec(first.slice(split))?.[1];
		if (number === undefined) return false;
		if (label !== undefined && split > 0) return label === number;
		return ownTags === undefined || ownTags.has(Number(number));
	});
}

/**
 * A row's keys across copies and passes: its entry id when it has one, and
 * its own value (which survives an entry id the host assigns later).
 */
export function piRichTextRowKeys(
	source: Record<string, unknown>,
	entryId: string | null | undefined,
): string[] {
	const value = piRichTextValueKey(source);
	return entryId ? [entryId, value] : [value];
}

/**
 * Dropped text never reaches the model: every user row whose plain copy is a
 * drop placeholder (piRichTextRowDropped) loses its rich copy, so the host
 * sends the placeholder from `content` (an attached image stays until the
 * old-image lane removes it). Runs on every pass of every kind before any
 * other question is asked about the row (found or not, kept or not, settled
 * or not), and on a replayed request. `ownTags` gives the store's message tag
 * numbers of the row at an index, when the caller can read them. Returns how
 * many rows it changed, their keys and the index of the first.
 */
export function deletePiRichTextOfDroppedRows(
	messages: readonly unknown[],
	entryIds: readonly (string | null | undefined)[] = [],
	ownTags?: (index: number) => ReadonlySet<number> | undefined,
): { rows: number; keys: string[]; first: number | undefined } {
	const changed = {
		rows: 0,
		keys: [] as string[],
		first: undefined as number | undefined,
	};
	for (let index = 0; index < messages.length; index += 1) {
		if (!piUserRowFromRichText(messages[index])) continue;
		const source = asRecord(messages[index]) as Record<string, unknown>;
		if (!piRichTextRowDropped(source, ownTags?.(index))) continue;
		changed.rows += 1;
		changed.first ??= index;
		changed.keys.push(...piRichTextRowKeys(source, entryIds[index]));
		delete source.richText;
	}
	return changed;
}

/**
 * Settle every user message the pass returns that carries `richText` (a
 * dropped one has already lost it, see deletePiRichTextOfDroppedRows). Messages
 * are edited in place so the maps the pass keeps by message object still find
 * them. `report` is called with the reason for a message the step leaves as
 * the host made it (PI_RICH_TEXT_LEFT_REASONS): it then behaves as before this
 * step existed. `changed` says whether the bytes the host sends for some row
 * now differ from the row it would build from the message it handed over;
 * `changedKeys` names those rows and `leftKeys` the rows sent as the host made
 * them (by entry id, else by the row's own value).
 */
export function settlePiRichTextRows(args: {
	messages: readonly unknown[];
	entryIds: readonly (string | null | undefined)[];
	snapshot: PiRichTextRowsSnapshot;
	report: (reason: string) => void;
	ownTags?: (index: number) => ReadonlySet<number> | undefined;
}): {
	deleted: number;
	listed: number;
	left: number;
	changed: boolean;
	changedKeys: string[];
	leftKeys: string[];
} {
	const result = {
		deleted: 0,
		listed: 0,
		left: 0,
		changed: false,
		changedKeys: [] as string[],
		leftKeys: [] as string[],
	};
	// Drops first, whoever calls this step (the end of the pass has already
	// done it, so there it finds nothing).
	const dropped = deletePiRichTextOfDroppedRows(
		args.messages,
		args.entryIds,
		args.ownTags,
	);
	if (dropped.rows > 0) {
		result.changed = true;
		result.changedKeys.push(...dropped.keys);
		result.deleted += dropped.rows;
	}
	for (let index = 0; index < args.messages.length; index += 1) {
		const message = args.messages[index];
		if (!piUserRowFromRichText(message)) continue;
		const source = asRecord(message) as Record<string, unknown>;
		const richText = source.richText;
		const keys = piRichTextRowKeys(source, args.entryIds[index]);
		const changed = () => {
			result.changed = true;
			result.changedKeys.push(...keys);
		};
		const leave = (reason: string) => {
			result.left += 1;
			result.leftKeys.push(...keys);
			args.report(reason);
		};
		const found = lookupPiRichTextRow(
			args.snapshot,
			source,
			args.entryIds[index],
		);
		// A list the host no longer holds is sent as this pass found it (a saved
		// request the pass restored, or another writer's change during the pass);
		// it is not settled by this pass, so it counts among the rows left as
		// they came, without a log line.
		if (found.kind === "saved") {
			result.leftKeys.push(...keys);
			continue;
		}
		if (found.kind === "left") {
			leave(found.reason);
			continue;
		}
		const { original } = found;
		if (!original.texts) {
			leave("its content held no text the step can read");
			continue;
		}
		const texts = textParts(source.content) ?? [];
		// A row whose bytes stay those of the host's form counts with the rows
		// sent as the host made them.
		const asHostMade = () => result.leftKeys.push(...keys);
		// An empty list would make the host send no row at all, so it is
		// deleted whatever `content` holds: never an empty list.
		if (flattenPiRichText(richText).length === 0) {
			delete source.richText;
			result.deleted += 1;
			if (texts.join("") !== "") changed();
			else asHostMade();
			continue;
		}
		if (!original.kept) {
			// The host builds the row from this field and ignores the text of
			// `content`. Here `content` was exactly the list's rendering, so with the
			// field gone the host sends `content`, the pass's edits included.
			delete source.richText;
			result.deleted += 1;
			if (JSON.stringify(texts) !== JSON.stringify(original.texts)) changed();
			else asHostMade();
			continue;
		}
		const settled = settleRendered(source.content, original.texts);
		if (settled.kind === "unchanged") {
			asHostMade();
			continue;
		}
		if (settled.kind === "inner") {
			leave(PI_RICH_TEXT_LEFT_REASONS.inner);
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
		changed();
	}
	return result;
}

/**
 * Rows the pass began with as rich-text rows (found by entry id) that reach
 * the end of the pass without the field: an earlier stage put back bytes this
 * session already sent (a resent request's raw tail, kept as served). Each is
 * sent as the host made it when its text is still the host's plain copy of a
 * plain list, otherwise in another form. `first` is the index of the first.
 */
export function piRichTextRowsWithoutField(args: {
	messages: readonly unknown[];
	entryIds: readonly (string | null | undefined)[];
	snapshot: PiRichTextRowsSnapshot;
}): {
	first: number | undefined;
	rows: { index: number; hostForm: boolean }[];
} {
	const result = {
		first: undefined as number | undefined,
		rows: [] as { index: number; hostForm: boolean }[],
	};
	for (let index = 0; index < args.messages.length; index += 1) {
		const source = asRecord(args.messages[index]);
		const entryId = args.entryIds[index];
		if (source?.role !== "user" || "richText" in source || !entryId) continue;
		const original = args.snapshot.byEntryId.get(entryId);
		if (!original) continue;
		result.first ??= index;
		result.rows.push({
			index,
			hostForm:
				!original.kept &&
				JSON.stringify(textParts(source.content) ?? []) ===
					JSON.stringify(original.texts),
		});
	}
	return result;
}

/*
 * Release of kept signed thinking behind rich rows sent in the host's form.
 *
 * Builds before the settle step sent a rich row as the host built it (no tag,
 * dropped text still present), and so does a request this build had to replay
 * (the saved request with the host's newest messages behind it, unsettled).
 * The first pass that settles such rows changes bytes in front of every signed
 * thinking block produced while they were sent unsettled, and on a
 * prefix-bound model those blocks are bound to the bytes before them. The
 * session's settle time T (rich-text-settle-time-pi.ts) separates the two
 * kinds of thinking: a block in an assistant message stamped before T was
 * produced while rows were still sent in the host's form, one stamped at or
 * after T after they were already sent settled. Evaluated on every pass, on
 * whatever branch the pass sees, so a branch reached later releases on its own
 * first pass; after the release the lane's persisted strip removes those
 * blocks for that branch and the condition is false from then on.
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
 * The one release rule (signed thinking is sent only behind the bytes it was
 * produced behind), asked twice per pass: at the start, before any stage, of
 * a pass that will settle, and at the end on the array the pass serves (see
 * rich-text-release-pi.ts). True when a rich user row stands in front of kept
 * signed thinking (not stripped by a persisted decision, `stripped` holds
 * those entry ids) in an assistant message stamped before `settledAt`, or
 * when nothing is stored yet. `richFrom`, when given, is the index of the
 * first rich row; the rows themselves may then have lost the field already.
 */
export function piRichTextRowsNeedRelease(args: {
	messages: readonly unknown[];
	entryIds: readonly (string | null | undefined)[];
	stripped: ReadonlySet<string>;
	settledAt: number | undefined;
	richFrom?: number;
}): boolean {
	let rich = false;
	for (let index = 0; index < args.messages.length; index += 1) {
		const message = args.messages[index];
		if (
			args.richFrom === undefined
				? piUserRowFromRichText(message)
				: index === args.richFrom
		) {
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
	return `rich text rows: a rich-text user message was left as the host made it (${reason}); Magic Context's edits to it do not reach the model`;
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
