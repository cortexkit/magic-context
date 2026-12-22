import {
	encodePiContentDecision,
	freezePiContentDecision,
	readToolReminderCutoff,
} from "@magic-context/core/features/magic-context/pi-content-decisions";
import { getSourceContents } from "@magic-context/core/features/magic-context/storage-source";
import type { TagEntry } from "@magic-context/core/features/magic-context/types";
import { stripSystemInjection } from "@magic-context/core/hooks/magic-context/system-injection-stripper";
import {
	peelLeadingMcTagNotation,
	stripTagPrefix,
} from "@magic-context/core/hooks/magic-context/tag-content-primitives";
import type { Database } from "@magic-context/core/shared/sqlite";
import { readPiIdentityDecisions } from "./pi-tag-identity-repair";
import { withoutPiLeadingTemporalMarker } from "./temporal-awareness-pi";

interface ReminderTarget {
	getContent?: () => string | null;
	setContent?: (content: string) => void;
}

/** Replay reminder decisions without fetching legacy sources for ordinary defer text. */
export function replayPiReminderStrips(args: {
	db: Database;
	sessionId: string;
	activeTags: readonly TagEntry[];
	targets: ReadonlyMap<number, ReminderTarget>;
	legacyReminderTagNumbers: ReadonlySet<number>;
	cacheBusting: boolean;
	/** The session's highest tag number before this pass tagged anything. */
	highestTagBeforePass: number;
	/** Whether this pass may change tool calls and results that were already sent. */
	mayRestoreToolResults: boolean;
	/**
	 * Called for each tool result that is only injected text and is sent whole.
	 * `restored` is true when an older release may have sent it without its text.
	 */
	onReminderResultSentWhole?: (tag: TagEntry, restored: boolean) => void;
}): Set<string> {
	// An unreadable ledger replays nothing and records nothing, so the damaged
	// field is never overwritten (readPiIdentityDecisions logs it once).
	const stored = readPiIdentityDecisions(args.db, args.sessionId);
	const decisions = stored ?? new Set<string>();
	const candidates = args.activeTags.map((tag) => {
		const target = args.targets.get(tag.tagNumber);
		const content = target?.getContent?.();
		return {
			tag,
			target,
			content,
			stripped: content ? stripSystemInjection(content) : null,
		};
	});
	// A bust must still recognize temporal-only legacy sources and freeze the
	// decision even if today's projection has nothing removable. Defer cannot
	// freeze decisions, so only a removable, undecided projection needs a source.
	const numbers = candidates
		.filter(
			({ tag, stripped }) =>
				!decisions.has(
					encodePiContentDecision("reminder-strip", tag.messageId),
				) &&
				(args.cacheBusting || stripped !== null),
		)
		.map(({ tag }) => tag.tagNumber);
	const sources = new Map<number, string>();
	for (let offset = 0; offset < numbers.length; offset += 500) {
		for (const [number, source] of getSourceContents(
			args.db,
			args.sessionId,
			numbers.slice(offset, offset + 500),
		)) {
			sources.set(number, source);
		}
	}
	// Tool results are never stripped, but older releases sent a result that was
	// only injected text without it, and its call without its arguments (see
	// readToolReminderCutoff). Setting the content below repeats both. Settle on
	// first use which tags may have been sent that way, so sessions without such
	// a result write nothing. Save before changing bytes: when a record cannot be
	// saved, this pass sends what the next one would also derive.
	const savedCutoff = readToolReminderCutoff(decisions);
	let settledCutoff: number | undefined;
	const sentWithoutTextThrough = (): number => {
		if (settledCutoff !== undefined) return settledCutoff;
		const wanted = args.mayRestoreToolResults
			? 0
			: (savedCutoff ?? args.highestTagBeforePass);
		const saved =
			savedCutoff === wanted ||
			(stored !== null &&
				freezePiContentDecision(
					args.db,
					args.sessionId,
					"tool-reminder-cutoff",
					String(wanted),
				));
		settledCutoff = saved ? wanted : (savedCutoff ?? Number.POSITIVE_INFINITY);
		return settledCutoff;
	};
	for (const { tag, target, content, stripped } of candidates) {
		if (!content) continue;
		const decision = encodePiContentDecision("reminder-strip", tag.messageId);
		let frozen = decisions.has(decision);
		const source = sources.get(tag.tagNumber) ?? "";
		const legacyTemporalOnly =
			source.trimStart().startsWith("<!-- +") &&
			withoutPiLeadingTemporalMarker(`${source}\n`).trim().length === 0;
		const legacyProjection =
			args.legacyReminderTagNumbers.has(tag.tagNumber) || legacyTemporalOnly;
		if (
			!frozen &&
			stored !== null &&
			args.cacheBusting &&
			legacyProjection &&
			freezePiContentDecision(
				args.db,
				args.sessionId,
				"reminder-strip",
				tag.messageId,
			)
		) {
			decisions.add(decision);
			frozen = true;
		}
		if (stripped === null) continue;
		// Old releases persisted the exact marker-only projection, not the raw
		// reminder. Replay that evidence even before the next rebuild adopts it.
		if (legacyTemporalOnly) {
			target?.setContent?.(
				peelLeadingMcTagNotation(content).tagPrefix + source,
			);
			continue;
		}
		// Older releases stored the stripped body. Its exact defer projection must
		// survive until a priced pass freezes the normal reminder-strip decision.
		const legacyStripped =
			!frozen && stripTagPrefix(source) === stripTagPrefix(stripped);
		// A tool tag has no stored source, so this match only says that nothing is
		// left of the result, not that an older release decided to strip it.
		if (
			legacyStripped &&
			tag.type === "tool" &&
			tag.tagNumber > sentWithoutTextThrough()
		) {
			args.onReminderResultSentWhole?.(
				tag,
				tag.tagNumber <= (savedCutoff ?? args.highestTagBeforePass),
			);
			continue;
		}
		if (frozen || legacyStripped) target?.setContent?.(stripped);
	}
	return decisions;
}
