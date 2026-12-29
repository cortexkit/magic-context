import { scheduleIncrementalIndex } from "@magic-context/core/features/magic-context/message-index-async";
import type { Database } from "@magic-context/core/shared/sqlite";
import { createPiMessageSource } from "./message-index-source-pi";
import { convertPiAssistantEntryById } from "./read-session-pi";

export interface PiMessageEndIndexDeps {
	schedule?: typeof scheduleIncrementalIndex;
}

/** Scheduling keys for ended messages Pi has not yet stored as entries. */
let unpersistedMessageSeq = 0;

/** The session entry that stores this exact message object, if Pi has stored it yet. */
function findEntryIdForMessage(
	branch: readonly unknown[] | undefined,
	message: object,
): string | undefined {
	if (!Array.isArray(branch)) return undefined;
	for (let index = branch.length - 1; index >= 0; index--) {
		const entry = branch[index] as {
			type?: unknown;
			id?: unknown;
			message?: unknown;
		} | null;
		if (
			entry?.type === "message" &&
			entry.message === message &&
			typeof entry.id === "string" &&
			entry.id.length > 0
		) {
			return entry.id;
		}
	}
	return undefined;
}

/** Oh My Pi can notify with a copy of the stored answer rather than its object. */
function findContinuedAnswerAnchor(
	branch: readonly unknown[] | undefined,
	ended: object,
): string | undefined {
	const { responseId, timestamp } = ended as {
		responseId?: unknown;
		timestamp?: unknown;
	};
	let found = false;
	for (let index = (branch?.length ?? 0) - 1; index >= 0; index--) {
		const entry = branch?.[index] as {
			type?: unknown;
			id?: unknown;
			message?: { role?: unknown; responseId?: unknown; timestamp?: unknown };
		} | null;
		if (entry?.type !== "message") continue;
		const message = entry.message;
		if (!found) {
			if (message?.role === "user") return undefined;
			if (message?.role !== "assistant") continue;
			found =
				typeof responseId === "string" && responseId.length > 0
					? responseId === message.responseId
					: typeof timestamp === "number" && timestamp === message.timestamp;
			if (!found) return undefined;
		}
		if (typeof entry.id === "string" && entry.id.length > 0) return entry.id;
	}
	return undefined;
}

/**
 * Queue the assistant message that just ended for the message search index.
 *
 * Raw messages are keyed by their session entry id, but a Pi AssistantMessage
 * carries no id, and Pi stores the message as an entry (assigning that id)
 * only after extension message_end handlers return. So the entry is looked up
 * by object identity when the index work runs, after its debounce, by which
 * time Pi has stored it. If the entry already exists now (a host that stores
 * first), its id is used directly.
 */
export function schedulePiAssistantIndexOnMessageEnd(
	db: Database,
	sessionId: string,
	endedMessage: unknown,
	session: {
		readBranch: () => readonly unknown[] | undefined;
	},
	deps: PiMessageEndIndexDeps = {},
): void {
	if (endedMessage === null || typeof endedMessage !== "object") return;
	if ((endedMessage as { role?: unknown }).role !== "assistant") return;
	const branch = session.readBranch();
	const storedId = findEntryIdForMessage(branch, endedMessage);
	const recoveryId =
		storedId ?? findContinuedAnswerAnchor(branch, endedMessage) ?? null;
	const schedulingId =
		storedId ?? `pi-message-end-pending:${++unpersistedMessageSeq}`;
	(deps.schedule ?? scheduleIncrementalIndex)(
		db,
		sessionId,
		schedulingId,
		Object.assign(
			createPiMessageSource(
				db,
				sessionId,
				session.readBranch,
				(branch, offset) => {
					const entryId =
						storedId ?? findEntryIdForMessage(branch, endedMessage);
					return entryId
						? convertPiAssistantEntryById(branch, entryId, offset)
						: null;
				},
			),
			{ recoveryId },
		),
	);
}
