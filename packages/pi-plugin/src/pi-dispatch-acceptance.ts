import {
	exactReusablePrefix,
	type LkgContentField,
} from "@magic-context/core/hooks/magic-context/lkg-slot";
import {
	type PiNativeDropExpectation,
	piNativeDropWireDifference,
} from "./native-replay-pi";
import { piCursorConversation } from "./pi-dispatch-cursor";
import {
	type PiForeignEvidence,
	type PiForeignRows,
	piWithoutForeignRows,
} from "./pi-dispatch-foreign";
import {
	piConversationFields,
	piHasManagedSignature,
} from "./pi-dispatch-identity";
import { readPiKiroRequest } from "./pi-dispatch-kiro";
import {
	type PiDispatchAlignedRow,
	type PiPreparedStructure,
	piDispatchRowCount,
	piPreparedStructureMismatch,
} from "./pi-dispatch-structure";

export interface PiDispatchDifference {
	kind: string;
	detail: string;
}

interface PreparedRequest {
	managedSignature?: string;
	cursorRoots?: readonly string[];
	nativeDrops?: readonly PiNativeDropExpectation[];
	preparedStructure?: PiPreparedStructure;
	foreignEvidence?: PiForeignEvidence;
	fullSent?: boolean;
	chainSent?: boolean;
	dispatchFields?: readonly LkgContentField[];
	chainDispatchFields?: readonly LkgContentField[];
}

/** Compare the host's provider representation before deciding whether a difference is harmful. */
export function piCompareDispatch(
	payload: unknown,
	checked: unknown,
	active: PreparedRequest,
	api: string | undefined,
	chained: boolean,
	difference?: PiDispatchDifference,
	onImageTrim?: Parameters<typeof piCheckPreparedDispatch>[3],
) {
	if (!difference && api === "kiro-api") {
		const kiro = readPiKiroRequest(checked);
		if ("unreadable" in kiro)
			difference = {
				kind: "unreadable Kiro request",
				detail: `provider request does not match this pass's managed dispatch (unreadable Kiro request: ${kiro.unreadable})`,
			};
		else if (!active.preparedStructure?.kiro)
			difference = {
				kind: "no Kiro plan",
				detail:
					"provider request does not match this pass's managed dispatch (the prepared history has no Kiro plan)",
			};
	}
	if (
		!difference &&
		!piHasManagedSignature(
			checked,
			active.managedSignature,
			active.cursorRoots,
			api,
		)
	)
		difference = {
			kind: "missing signature",
			detail:
				api === "cursor-agent"
					? "provider request does not match this pass's managed dispatch (Cursor root hash did not match and active message has no current receipt signature)"
					: "provider request does not match this pass's managed dispatch (missing current receipt signature)",
		};
	const fields = piConversationFields(payload, api);
	if (!fields)
		difference ??= {
			kind: "unknown conversation",
			detail: "provider conversation identity could not be established",
		};
	const nativeDrop = piNativeDropWireDifference(checked, active.nativeDrops);
	if (nativeDrop)
		difference ??= {
			kind: "native drop",
			detail: `provider request does not match this pass's managed dispatch (prepared turn structure); ${nativeDrop.detail}`,
		};
	// An opener does not prove that the rest of the history is current. Compare
	// turns only when the prepared plan models what this provider sends.
	const body = checked as { messages?: unknown; input?: unknown };
	const prepared = active.preparedStructure;
	const skipReason = difference
		? undefined
		: piCursorConversation(checked)
			? "Cursor history blob IDs do not expose prepared turn structure"
			: prepared
				? (prepared.structuralSkipReason ??
					(prepared.api &&
					body?.messages === undefined &&
					Array.isArray(body?.input) &&
					!prepared.responsesMessages
						? "provider selected Responses items without a matching history plan"
						: undefined))
				: "prepared history representation is not modeled";
	if (chained && skipReason)
		difference ??= {
			kind: "no chained plan",
			detail:
				"provider request does not match this pass's managed dispatch (chained continuation requires a modeled prepared history)",
		};
	const structure =
		difference || skipReason
			? undefined
			: piCheckPreparedDispatch(
					checked,
					prepared,
					active.foreignEvidence,
					onImageTrim,
				);
	if (structure?.mismatch)
		difference = {
			kind: "prepared rows",
			detail: `provider request does not match this pass's managed dispatch (prepared turn structure); ${structure.mismatch}`,
		};
	const admittedFields = chained
		? active.chainDispatchFields
		: active.dispatchFields;
	if (
		!difference &&
		fields &&
		(chained ? active.chainSent : active.fullSent) &&
		(!admittedFields ||
			exactReusablePrefix(
				[{ id: "conversation", fields }],
				[{ id: "conversation", fields: admittedFields }],
			) !== 1)
	)
		difference = {
			kind: "retry",
			detail: "provider request does not match this pass's managed dispatch",
		};
	return {
		difference,
		nativeDrop,
		fields,
		skipReason,
		foreign: structure?.foreign,
	};
}

/** Existing provider matching remains authoritative before and after removing inserts. */
export function piCheckPreparedDispatch(
	payload: unknown,
	prepared: PiPreparedStructure | undefined,
	evidence: PiForeignEvidence | undefined,
	onImageTrim?: (counts: {
		planned: number;
		actual: number;
		trimmed: number;
	}) => void,
	onComparatorRun?: () => void,
): { mismatch?: string; foreign?: PiForeignRows } {
	onComparatorRun?.();
	const mismatch = piPreparedStructureMismatch(payload, prepared, onImageTrim);
	if (!mismatch) return {};
	// A Kiro request merges user messages into one string, so another
	// extension's message is no separate row that could be taken out.
	if (prepared?.kiro) return { mismatch };
	const rowCounts = /expectedRows=(\d+) actualRows=(\d+)/u.exec(mismatch);
	// Reuse an exact count from the original comparator. Variable row plans
	// need the conservative reader instead; the hint never proves admission.
	const countHint =
		rowCounts &&
		/comparison=(?:count|call count|result count)$/u.test(mismatch) &&
		!prepared?.anthropicOptional &&
		!prepared?.responsesAlternatives &&
		!prepared?.imageBudget
			? Number(rowCounts[2])
			: undefined;
	const foreign = piWithoutForeignRows(
		payload,
		evidence,
		(prefix) => piDispatchRowCount(prefix, prepared),
		(filtered) => {
			onComparatorRun?.();
			let alignment: readonly PiDispatchAlignedRow[] | undefined;
			return piPreparedStructureMismatch(
				filtered,
				prepared,
				onImageTrim,
				(rows) => {
					alignment = rows;
				},
			)
				? undefined
				: alignment;
		},
		countHint,
	);
	// The analysis returns a payload only after tag binding and the unchanged
	// comparator pass; an explanatory reason can never accompany acceptance.
	if (foreign.payload !== undefined && !foreign.reason) return { foreign };
	// Counts are the comparator's normalized rows, used here to pick a headline, not to rule out a replaced or inserted row.
	const reason =
		(foreign.reason === "not-text-user" ||
			foreign.reason === "session-content" ||
			foreign.reason === "tool-pair") &&
		rowCounts &&
		Number(rowCounts[2]) <= Number(rowCounts[1])
			? "prepared-row"
			: (foreign.reason ?? "prepared-row");
	const rule =
		reason === "limit" ||
		reason === "search-limit" ||
		reason === "ambiguous-rewrite"
			? 4
			: reason === "session-content" || reason === "unreadable-branch"
				? 3
				: reason === "not-text-user" || reason === "tool-pair"
					? 2
					: 1;
	const detail =
		reason === "ambiguous-rewrite"
			? ` gapPrepared=${foreign.gapPrepared ?? 0} gapWire=${foreign.gapWire ?? 0} gapChars=${foreign.gapChars ?? 0}; another extension is adding messages beside a rewritten untagged prepared row (maximum 4 rows, 32768 characters)`
			: reason === "search-limit"
				? "; another extension is adding messages after Magic Context's pass; bounded reconciliation search exhausted (maximum 64 comparator runs)"
				: reason === "limit"
					? "; another extension is adding messages after Magic Context's pass (maximum 4 rows, 32768 characters)"
					: reason === "unreadable-branch"
						? "; the host's complete session entries could not be read"
						: foreign.reason === "session-content"
							? "; a message in the request is identical to session content at another position; this check cannot tell what added it"
							: foreign.reason === "tool-pair"
								? "; a message in the request sits inside an open tool exchange; this check cannot tell what added it"
								: "";
	return {
		mismatch: `${mismatch}; foreign rule=${rule} reason=${reason} count=${foreign.count} chars=${foreign.chars}${detail}`,
	};
}
