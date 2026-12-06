import { isPrefixBoundThinkingModel } from "@magic-context/core/features/magic-context/overflow-detection";
import { applyPiProactiveThinkingStrip } from "./provider-error-recovery-pi";
import { releasePiRichTextFirstPass } from "./rich-text-first-pass-pi";
import { asRecord, piUserRowFromRichText } from "./rich-text-parts-pi";
import {
	deletePiRichTextOfDroppedRows,
	type PiRichTextRowsSnapshot,
	piRichTextRowKeys,
	piRichTextRowLeftLine,
	piRichTextRowsNeedRelease,
	piRichTextRowsWithoutField,
	settlePiRichTextRows,
} from "./rich-text-rows-pi";
import {
	type PiRichTextRowBytes,
	piRichTextRowBytesKeys,
	piRichTextRowDigest,
} from "./rich-text-sent-bytes-pi";
import {
	notePiRichTextRowBytes,
	type PiRichTextSettleDecision,
	piRichTextBytesRecorded,
	piRichTextRowBytesChanged,
} from "./rich-text-settle-time-pi";

/*
 * The end-of-pass half of the release of kept signed thinking behind rich-text
 * user rows (the rule itself is piRichTextRowsNeedRelease).
 *
 * Signed thinking on a prefix-bound model is valid only behind the bytes it
 * was produced behind. A pass that sends every rich row exactly as the host
 * holds it changes nothing and releases nothing. A pass that sends a rich row
 * in another form (settled, or a dropped row whose rich copy was deleted) may
 * keep a block only when it was produced behind settled rows: the settle time
 * T is stored, the block is stamped at or after T, and no request went out
 * unsettled since T. The start of the pass already released for what it knew
 * then (T and the stamps, a replay). This step asks again on the array the
 * pass serves, with what only the end knows: whether a dropped row changed on
 * a pass before T, whether a row is about to be sent with other bytes than
 * the last served main request sent it with (then T counts as now), and
 * whether a block is still on the wire although the start counted it as
 * stripped (a release whose request was replaced by a replay). When the
 * answer is yes, every signed block is removed, as the start-of-pass release
 * does.
 */

/** Index of the first user row that carries `richText`, before any is settled. */
export function firstPiRichTextRowIndex(
	messages: readonly unknown[],
): number | undefined {
	const index = messages.findIndex((message) => piUserRowFromRichText(message));
	return index < 0 ? undefined : index;
}

function stripSignedThinking(messages: readonly unknown[]): number {
	let stripped = 0;
	for (const message of messages) {
		const source = asRecord(message);
		if (source?.role !== "assistant" || !Array.isArray(source.content))
			continue;
		const kept = source.content.filter((part) => {
			const type = asRecord(part)?.type;
			return (
				type !== "thinking" &&
				type !== "redactedThinking" &&
				type !== "redacted_thinking"
			);
		});
		stripped += source.content.length - kept.length;
		if (kept.length !== source.content.length) source.content = kept;
	}
	return stripped;
}

/**
 * Removes every signed block from `messages` when a kept block stands behind
 * a changed rich row without its proof. A main pass saves the strip with the
 * session's other thinking omissions, and throws when that write fails (the
 * pass is then refused: nothing is sent); a side pass strips for its own
 * request and saves nothing. Returns whether it released.
 */
export function releasePiRichTextThinkingAtEnd(args: {
	db: Parameters<typeof applyPiProactiveThinkingStrip>[0]["db"];
	sessionId: string;
	sideTurn: boolean;
	provider: string | undefined;
	model: string | undefined;
	/** The array this pass serves, after the settle step. */
	messages: unknown[];
	entryIds: readonly (string | undefined)[];
	/** First rich row of `messages`, read before the settle step. */
	richFrom: number | undefined;
	/** A rich row is sent in another form than the host holds it. */
	changed: boolean;
	/** T as this pass compares with (the present after a replay or a failed move). */
	settledAt: number | undefined;
	/** A row is sent in the other form than the last main pass sent it in. */
	flips: boolean;
	now: number;
	report: (line: string) => void;
}): boolean {
	if (!args.changed || args.richFrom === undefined) return false;
	if (!isPrefixBoundThinkingModel(args.provider, args.model)) return false;
	if (
		!piRichTextRowsNeedRelease({
			messages: args.messages,
			entryIds: args.entryIds,
			stripped: new Set(),
			// A row whose bytes changed since the last served request releases
			// every kept block behind it, whatever its stamp: each was produced
			// before this request.
			settledAt: args.flips ? undefined : args.settledAt,
			richFrom: args.richFrom,
		})
	)
		return false;
	if (args.sideTurn) {
		stripSignedThinking(args.messages);
	} else {
		applyPiProactiveThinkingStrip({
			db: args.db,
			sessionId: args.sessionId,
			messages: args.messages,
			entryIds: args.entryIds,
			provider: args.provider,
			model: args.model,
			cacheBustingPass: true,
			stripActiveTurn: true,
			requirePersistence: true,
			report: args.report,
		});
	}
	args.report(
		"rich text rows: signed thinking stands behind a changed rich row without proof it was produced behind it; releasing kept signed thinking at the end of the pass",
	);
	return true;
}

/**
 * The end of a context pass for a session with rich-text user rows, on the
 * array the pass serves, after every edit: drops first (a dropped row is sent
 * as its placeholder, on every pass), then the settle step when the pass
 * settles, then the release. `busted` says whether the bytes the host sends
 * changed in a way the pass's cache-bust result must report: the first settle
 * after requests sent rows unsettled, a row about to be sent with other bytes
 * than the last served main request sent it with, a dropped row changed while
 * no T is stored, or a release here. `record` notes the bytes of every rich
 * row for the next pass's comparison; the caller runs it only when this
 * pass's request is returned, so a pass that fails later records nothing.
 */
export function finishPiRichTextRows(args: {
	db: Parameters<typeof applyPiProactiveThinkingStrip>[0]["db"];
	sessionId: string;
	sideTurn: boolean;
	provider: string | undefined;
	model: string | undefined;
	messages: unknown[];
	entryIds: readonly (string | undefined)[];
	snapshot: PiRichTextRowsSnapshot;
	decision: PiRichTextSettleDecision | undefined;
	now: number;
	log: (line: string) => void;
	/** The store's message tag numbers of the row at an index (piRichTextRowDropped). */
	ownTags?: (index: number) => ReadonlySet<number> | undefined;
	/** The session's stored settle time T, whatever this pass decided. */
	storedSettledAt?: number;
	/** The messages of the persisted last-good request, if there is one. */
	savedRequest?: () => readonly unknown[] | undefined;
}): { busted: boolean; record: () => void } {
	// Rows that already lost the field before this step (see
	// piRichTextRowsWithoutField) count in the record of sent bytes and in
	// where the rich rows begin.
	const withoutField = piRichTextRowsWithoutField({
		messages: args.messages,
		entryIds: args.entryIds,
		snapshot: args.snapshot,
	});
	const firstWithField = firstPiRichTextRowIndex(args.messages);
	const richFrom =
		firstWithField === undefined
			? withoutField.first
			: Math.min(firstWithField, withoutField.first ?? firstWithField);
	// The rich rows of this request, with their keys read before any of them
	// is changed below.
	const hostFormWithoutField = new Map(
		withoutField.rows.map((row) => [row.index, row.hostForm]),
	);
	const richIndices: number[] = [];
	const keysBefore = new Map<number, string[]>();
	for (let index = 0; index < args.messages.length; index += 1) {
		if (piUserRowFromRichText(args.messages[index])) {
			richIndices.push(index);
			keysBefore.set(
				index,
				piRichTextRowKeys(
					asRecord(args.messages[index]) as Record<string, unknown>,
					args.entryIds[index],
				),
			);
		} else if (hostFormWithoutField.has(index)) richIndices.push(index);
	}
	const dropped = deletePiRichTextOfDroppedRows(
		args.messages,
		args.entryIds,
		args.ownTags,
	);
	const settles = args.decision?.settle === true;
	const settled = settles
		? settlePiRichTextRows({
				messages: args.messages,
				entryIds: args.entryIds,
				snapshot: args.snapshot,
				report: (reason) => {
					const line = piRichTextRowLeftLine(args.sessionId, reason);
					if (line) args.log(line);
				},
				ownTags: args.ownTags,
			})
		: undefined;
	const changedKeys = [...dropped.keys, ...(settled?.changedKeys ?? [])];
	const changed = changedKeys.length > 0;
	const changedSet = new Set(changedKeys);
	const leftSet = new Set(settled?.leftKeys ?? []);
	const keys = piRichTextRowBytesKeys(args.messages, richIndices);
	const rows: PiRichTextRowBytes[] = richIndices.map((index, position) => {
		const before = keysBefore.get(index);
		// Sent as the host made it, for the rule of a process's first pass: a
		// row the settle step left as it came, or one that lost its field before
		// this step with the host's own plain copy. A pass that does not settle
		// names no row here (a pass before T has nothing it could have settled).
		const hostForm =
			before === undefined
				? hostFormWithoutField.get(index) === true
				: settled !== undefined &&
					!before.some((key) => changedSet.has(key)) &&
					before.some((key) => leftSet.has(key));
		return {
			key: keys[position] as string,
			digest: piRichTextRowDigest(args.messages[index]),
			hostForm,
		};
	});
	// The first pass of this process on a session that settled rich rows
	// (T is stored) or was served before (a saved request exists): the saved
	// request vouches for the kept thinking (rich-text-first-pass-pi.ts) in
	// place of the rule for a process without a record. This step runs only
	// for a pass with rich-text rows, so sessions without them are not
	// affected.
	const saved =
		args.savedRequest !== undefined &&
		!piRichTextBytesRecorded(args.db, args.sessionId)
			? args.savedRequest()
			: undefined;
	const firstOfProcess =
		args.savedRequest !== undefined &&
		!piRichTextBytesRecorded(args.db, args.sessionId) &&
		(args.storedSettledAt !== undefined || saved !== undefined);
	const flips =
		!firstOfProcess && piRichTextRowBytesChanged(args.db, args.sessionId, rows);
	const released = releasePiRichTextThinkingAtEnd({
		db: args.db,
		sessionId: args.sessionId,
		sideTurn: args.sideTurn,
		provider: args.provider,
		model: args.model,
		messages: args.messages,
		entryIds: args.entryIds,
		richFrom,
		changed: changed || flips,
		settledAt: settles ? args.decision?.settledAt : undefined,
		flips,
		now: args.now,
		report: args.log,
	});
	const first = firstOfProcess
		? releasePiRichTextFirstPass({
				db: args.db,
				sessionId: args.sessionId,
				sideTurn: args.sideTurn,
				provider: args.provider,
				model: args.model,
				messages: args.messages,
				entryIds: args.entryIds,
				saved,
				report: args.log,
			})
		: undefined;
	return {
		busted:
			!args.sideTurn &&
			(released ||
				flips ||
				first?.differs === true ||
				(dropped.rows > 0 && !settles) ||
				(args.decision?.firstAfterUnsettled === true && changed)),
		record: () => {
			if (!args.sideTurn) notePiRichTextRowBytes(args.db, args.sessionId, rows);
		},
	};
}

/**
 * A resent request (the saved request with the host's newest messages
 * behind it), after it was brought up to the store's drops: dropped rows go
 * out as their placeholder (deletePiRichTextOfDroppedRows), and when that
 * changed a row in front of signed thinking on a prefix-bound model, every
 * signed block is removed from this request only, as a side pass does: the
 * thinking was produced behind the row's earlier bytes, and nothing is saved.
 * Returns how many rows changed and whether thinking was removed.
 */
export function finishPiRichTextReplay(args: {
	messages: unknown[];
	entryIds?: readonly (string | null | undefined)[];
	provider: string | undefined;
	model: string | undefined;
	ownTags?: (index: number) => ReadonlySet<number> | undefined;
}): { rows: number; released: boolean } {
	const dropped = deletePiRichTextOfDroppedRows(
		args.messages,
		args.entryIds,
		args.ownTags,
	);
	if (
		dropped.first === undefined ||
		!isPrefixBoundThinkingModel(args.provider, args.model) ||
		!args.messages.slice(dropped.first + 1).some(carriesSignedThinking)
	)
		return { rows: dropped.rows, released: false };
	stripSignedThinking(args.messages);
	return { rows: dropped.rows, released: true };
}

function carriesSignedThinking(message: unknown): boolean {
	const source = asRecord(message);
	return (
		source?.role === "assistant" &&
		Array.isArray(source.content) &&
		source.content.some((part) => {
			const type = asRecord(part)?.type;
			return (
				type === "thinking" ||
				type === "redactedThinking" ||
				type === "redacted_thinking"
			);
		})
	);
}
