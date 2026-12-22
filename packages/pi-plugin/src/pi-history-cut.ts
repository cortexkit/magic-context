/**
 * The history cut: which raw Pi messages a summary boundary removes from the
 * request, and which one it keeps. The request's cut (inject-compartments-pi.ts)
 * and the Pi compaction marker that trims the host's own branch
 * (compaction-marker-manager-pi.ts, pi-historian-runner.ts, pi-recomp-marker.ts)
 * both decide it here. The marker's kept entry is the first message the
 * request's cut keeps, computed over the same branch entries the request is
 * built from, so the marker never hides a message the request keeps. Where the
 * request keeps more than the first entry after the summary (the prompt of a
 * turn the summary ends inside, an orphan tool result, a custom message), the
 * marker keeps it too, even where it used to start later.
 */
import { SYNTH_USER_ID_PREFIX } from "./read-session-pi";
import { isPiSystemEntry } from "./system-entry-pi";

/**
 * Whether a branch entry becomes a message in the context Pi builds a request
 * from (buildSessionContext): a message entry, a custom message, or a branch
 * summary that carries a summary.
 */
export function isPiContextEmitEligible(
	entry: unknown,
): entry is { id: string } {
	if (!entry || typeof entry !== "object") return false;
	const row = entry as { type?: unknown; id?: unknown; summary?: unknown };
	if (typeof row.id !== "string") return false;
	return (
		row.type === "message" ||
		row.type === "custom_message" ||
		(row.type === "branch_summary" &&
			typeof row.summary === "string" &&
			row.summary.length > 0)
	);
}

/**
 * The message the cut reads for a branch entry, with the role Pi gives it in
 * the context (`custom` for a custom message, `branchSummary` for a branch
 * summary), or undefined for an entry that adds no context message.
 */
function piCutMessageForEntry(entry: unknown): PiCutMessage | undefined {
	if (!isPiContextEmitEligible(entry)) return undefined;
	const row = entry as { type?: unknown; message?: unknown };
	if (row.type === "custom_message") return { role: "custom" };
	if (row.type === "branch_summary") return { role: "branchSummary" };
	return row.message && typeof row.message === "object"
		? (row.message as PiCutMessage)
		: undefined;
}

/** The fields of a Pi message the cut reads. */
export interface PiCutMessage {
	role?: unknown;
	content?: unknown;
	toolCallId?: unknown;
	stopReason?: unknown;
}

/**
 * The messages at the given indexes that the cut at `cutoffIndex` removes: every
 * message up to and including the boundary except Pi system entries, the halves
 * of tool calls split by it, and not the prompt keptPromptIndex keeps.
 *
 * Both halves of a split call go, whichever side of the boundary each is on: a
 * removed call takes its results, and a removed result takes its call, which
 * takes that call's other results. Ownership is scoped by the owning assistant
 * message index, not by bare callId: Pi may reuse callIds across turns, and a
 * global callId match can delete a valid kept-tail pair from a later turn. Pair
 * ownership is inferred from the nearest assistant carrying that callId
 * (backward first, then forward for legacy shapes where a result precedes its
 * call).
 *
 * `promptReachesBoundary` applies when the boundary was placed by branch
 * position rather than found among the messages (see keptPromptIndex).
 */
export function planPiHistoryCut(
	messages: readonly unknown[],
	cutoffIndex: number,
	promptReachesBoundary?: (index: number) => boolean,
): Set<number> {
	const remove = new Set<number>();
	for (let i = 0; i <= cutoffIndex; i++) {
		if (!isPiSystemEntry(messages[i])) remove.add(i);
	}

	// Every assistant up to the boundary is removed, so only pairs with one half
	// after it are open. Reading a message's content can be expensive (Oh My Pi
	// keeps old bodies on disk and loads one for good when it is read), so older
	// calls are read only to place those pairs.
	const removedResultIndex = new Map<string, number>();
	for (const index of remove) {
		const msg = messages[index] as PiCutMessage | undefined;
		const callId = msg?.role === "toolResult" && getPiToolResultCallId(msg);
		if (callId && !removedResultIndex.has(callId))
			removedResultIndex.set(callId, index);
	}
	// A result up to the boundary belongs to a call after it only when no message
	// before the result made that call. If that holds for any result with a call
	// id, it holds for the first one, so only the first needs a lookup.
	const keptCallIds = new Set<string>();
	for (let i = cutoffIndex + 1; i < messages.length; i++) {
		const msg = messages[i] as PiCutMessage | undefined;
		if (msg?.role !== "assistant") continue;
		for (const callId of getPiToolCallIds(msg)) keptCallIds.add(callId);
	}
	for (const callId of keptCallIds) {
		const index = removedResultIndex.get(callId);
		const ownerIndex =
			index === undefined
				? null
				: findToolResultOwnerAssistantIndex(messages, index, callId);
		if (ownerIndex !== null) remove.add(ownerIndex);
	}
	for (let i = cutoffIndex + 1; i < messages.length; i++) {
		const msg = messages[i] as PiCutMessage | undefined;
		const callId = msg?.role === "toolResult" && getPiToolResultCallId(msg);
		const ownerIndex = callId
			? findToolResultOwnerAssistantIndex(messages, i, callId)
			: null;
		if (ownerIndex !== null && remove.has(ownerIndex)) remove.add(i);
	}
	// The kept prompt is a user message, which tool pairing never removes, so taking
	// it out of the cut afterwards leaves the tool pairs as settled above.
	// It is chosen from what remains after the cut, so a call removed above
	// after the boundary does not count as the turn going on.
	const keptPrompt = keptPromptIndex(
		messages,
		cutoffIndex,
		remove,
		promptReachesBoundary,
	);
	if (keptPrompt >= 0) remove.delete(keptPrompt);
	return remove;
}

/**
 * The first message the cut keeps that is not a Pi system entry, or -1 while
 * the cut keeps none yet. The cut keeps system entries in place; a compaction
 * marker never starts at one, because Pi's compaction snapshot carries their
 * effective state.
 */
export function firstMessageKeptByPiHistoryCut(
	messages: readonly unknown[],
	remove: ReadonlySet<number>,
): number {
	for (let i = 0; i < messages.length; i++) {
		if (!remove.has(i) && !isPiSystemEntry(messages[i])) return i;
	}
	return -1;
}

export type PiMarkerKeptEntry =
	| { kind: "resolved"; entryId: string }
	| { kind: "waiting" }
	| { kind: "missing" };

/**
 * The entry a Pi compaction marker keeps first for a summary ending at
 * `endMessageId`: the first message the request's history cut keeps, computed
 * over the branch entries Pi builds the request's context from, with the roles
 * that context gives them. The marker therefore never hides a message the
 * request keeps. When the summary ends inside a turn, the cut keeps that turn's
 * prompt (a `/ctx-recomp` run while a reply streams ends on the prompt or a
 * tool result of the live turn); when the next prompt follows the summary, the
 * cut keeps whatever lies between, such as a custom message, a branch summary
 * or an orphan tool result, and the marker starts there.
 *
 * A folded tool-result boundary (`synth-user-<id>`) is the result entry `<id>`,
 * as the cut reads it. `waiting`: no message follows the boundary yet, or the
 * cut keeps none. `missing`: the boundary message is not on this branch, and
 * the caller places the marker by the summary's stored raw-message ordinal
 * instead (resolvePiFirstKeptEntry).
 */
export function resolvePiMarkerKeptEntry(
	branchEntries: readonly unknown[],
	endMessageId: string,
): PiMarkerKeptEntry {
	const boundaryId = endMessageId.startsWith(SYNTH_USER_ID_PREFIX)
		? endMessageId.slice(SYNTH_USER_ID_PREFIX.length)
		: endMessageId;
	if (boundaryId.length === 0) return { kind: "missing" };
	const messages: PiCutMessage[] = [];
	const ids: string[] = [];
	for (const entry of branchEntries) {
		const message = piCutMessageForEntry(entry);
		const id = (entry as { id: string }).id;
		if (!message || id.length === 0) continue;
		messages.push(message);
		ids.push(id);
	}
	const cutoffIndex = ids.indexOf(boundaryId);
	if (cutoffIndex < 0) return { kind: "missing" };
	// With nothing after the boundary yet, the cut cannot tell whether the turn
	// it ends in is closed: it keeps that turn's prompt now, and drops it once
	// the next prompt arrives. Wait for the next message, as the marker always
	// has for a summary that reaches the end of the branch.
	if (!messages.slice(cutoffIndex + 1).some((m) => !isPiSystemEntry(m)))
		return { kind: "waiting" };
	const kept = firstMessageKeptByPiHistoryCut(
		messages,
		planPiHistoryCut(messages, cutoffIndex),
	);
	return kept < 0
		? { kind: "waiting" }
		: { kind: "resolved", entryId: ids[kept] as string };
}

/**
 * The one message at or before the cut point that the cut keeps, or -1: the
 * last user prompt at or before it, while the boundary sits inside that
 * prompt's turn. The turn is closed when the first user or assistant message
 * after the cut point that the cut does not remove (`removed`) is a user
 * prompt. A failed reply does not count there, because Pi hides one before it
 * retries and may show it again after a restart. On the branch-position path
 * the boundary must also follow the prompt with no other user prompt between
 * them (`promptReachesBoundary`), which matters when the hidden boundary is
 * itself a prompt.
 *
 * Why: a summary can end inside the live turn, for example a full rebuild of
 * every summary (the `/ctx-recomp` command) that ends on the last raw message,
 * here a failed reply Pi hid. Cutting
 * there would remove the prompt the model is answering. The rule reads only the
 * messages around the boundary, never which prompt is newest, so later passes
 * keep the same cut, and finding the boundary by id or by branch position keeps
 * the same prompt. The prompt stays served even though the summary covers it.
 *
 * Cache: a boundary that closes a turn keeps nothing, so those cuts are
 * unchanged. A session whose boundary sits inside a turn, live or older, gets
 * that turn's prompt back once, on the first pass after this rule shipped, and
 * keeps it until a newer summary moves the boundary.
 *
 * Known one-time flip: if Pi exits while it retries a hidden failed reply that
 * ends the summary, the person's next prompt lands right after the boundary,
 * the turn reads as closed, and the prompt kept until then is cut once.
 */
function keptPromptIndex(
	messages: readonly unknown[],
	cutoffIndex: number,
	removed: ReadonlySet<number>,
	promptReachesBoundary?: (index: number) => boolean,
): number {
	let promptIndex = -1;
	for (let i = cutoffIndex; i >= 0; i--) {
		if ((messages[i] as PiCutMessage | undefined)?.role === "user") {
			promptIndex = i;
			break;
		}
	}
	if (promptIndex < 0) return -1;
	for (let i = cutoffIndex + 1; i < messages.length; i++) {
		if (removed.has(i)) continue;
		const message = messages[i] as PiCutMessage | undefined;
		if (message?.role === "user") return -1;
		if (message?.role === "assistant" && message.stopReason !== "error") break;
	}
	if (promptReachesBoundary && !promptReachesBoundary(promptIndex)) return -1;
	return promptIndex;
}

function findToolResultOwnerAssistantIndex(
	messages: readonly unknown[],
	resultIndex: number,
	callId: string,
): number | null {
	for (let i = resultIndex - 1; i >= 0; i--) {
		const msg = messages[i] as PiCutMessage | undefined;
		if (msg?.role === "assistant" && getPiToolCallIds(msg).includes(callId)) {
			return i;
		}
	}
	for (let i = resultIndex + 1; i < messages.length; i++) {
		const msg = messages[i] as PiCutMessage | undefined;
		if (msg?.role === "assistant" && getPiToolCallIds(msg).includes(callId)) {
			return i;
		}
	}
	return null;
}

function getPiToolCallIds(message: PiCutMessage): string[] {
	if (!Array.isArray(message.content)) return [];
	const ids: string[] = [];
	for (const part of message.content) {
		if (
			part &&
			typeof part === "object" &&
			(part as Record<string, unknown>).type === "toolCall" &&
			typeof (part as Record<string, unknown>).id === "string"
		) {
			ids.push((part as Record<string, unknown>).id as string);
		}
	}
	return ids;
}

function getPiToolResultCallId(message: PiCutMessage): string | null {
	const callId = message.toolCallId;
	return typeof callId === "string" && callId.length > 0 ? callId : null;
}
