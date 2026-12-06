import { isPrefixBoundThinkingModel } from "@magic-context/core/features/magic-context/overflow-detection";
import { applyPiProactiveThinkingStrip } from "./provider-error-recovery-pi";
import { asRecord, piUserRowFromRichText } from "./rich-text-parts-pi";
import {
	deletePiRichTextOfDroppedRows,
	type PiRichTextRowsSnapshot,
	piRichTextRowLeftLine,
	piRichTextRowsNeedRelease,
	piRichTextRowsWithoutField,
	settlePiRichTextRows,
} from "./rich-text-rows-pi";
import {
	notePiRichTextRowForms,
	type PiRichTextSettleDecision,
	piRichTextRowFormsFlip,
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
 * a pass before T, whether a row is sent in another form than the last main
 * request sent it (then T counts as now), and whether a block is still on the
 * wire although the start counted it as stripped (a release whose request was
 * replaced by a replay). When the answer is yes, every signed block is
 * removed, as the start-of-pass release does.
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
			settledAt: args.flips ? args.now : args.settledAt,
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
 * settles, then the release. Returns whether the bytes the host sends changed
 * in a way the pass's cache-bust result must report: the first settle after
 * requests sent rows unsettled, a row sent in another form than the last main
 * request sent it, a dropped row changed while no T is stored, or a release
 * here.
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
}): { busted: boolean } {
	// Rows that already lost the field before this step (see
	// piRichTextRowsWithoutField) count in the record of forms and in where
	// the rich rows begin.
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
	const dropped = deletePiRichTextOfDroppedRows(args.messages, args.entryIds);
	const settled =
		args.decision?.settle === true
			? settlePiRichTextRows({
					messages: args.messages,
					entryIds: args.entryIds,
					snapshot: args.snapshot,
					report: (reason) => {
						const line = piRichTextRowLeftLine(args.sessionId, reason);
						if (line) args.log(line);
					},
				})
			: undefined;
	const changedKeys = [...dropped.keys, ...(settled?.changedKeys ?? [])];
	const changed = changedKeys.length > 0;
	const forms = {
		left: [...(settled?.leftKeys ?? []), ...withoutField.left],
		changed: [...changedKeys, ...withoutField.changed],
	};
	const flips = piRichTextRowFormsFlip(args.db, args.sessionId, forms);
	if (!args.sideTurn) notePiRichTextRowForms(args.db, args.sessionId, forms);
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
		settledAt:
			args.decision?.settle === true ? args.decision.settledAt : undefined,
		flips,
		now: args.now,
		report: args.log,
	});
	return {
		busted:
			!args.sideTurn &&
			(released ||
				flips ||
				(dropped.rows > 0 && args.decision?.settle !== true) ||
				(args.decision?.firstAfterUnsettled === true && changed)),
	};
}
