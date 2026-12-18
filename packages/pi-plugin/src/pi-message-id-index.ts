import type { ContextEvent } from "@earendil-works/pi-coding-agent";

type PiAgentMessage = ContextEvent["messages"][number];

export type PiMessageIdByIndex = Map<number, string>;

/**
 * Build an index→entryId map for the CURRENT `messages` array.
 *
 * # Why a per-call rebuild keyed by reference, not a frozen positional array
 *
 * `strictEntryIds` is a positional array resolved against the ORIGINAL
 * `event.messages` at pass start. `runPipeline` then structurally mutates the
 * array in place — compartment-boundary trim and `stripPiDroppedPlaceholderMessages`
 * both `splice()` messages out, shifting every later index. Any consumer that
 * runs AFTER those splices (sticky reminders, note nudges, auto-search hints)
 * must NOT index the stale positional `strictEntryIds[]` against the shifted
 * array — index N no longer points at the same message, so anchors would resolve
 * to the wrong SessionEntry id and replay/prune on the wrong message (the Pi
 * analogue of the #81 positional-drift class).
 *
 * Reference identity survives splices (splicing changes positions, not object
 * identity). When `entryIdByRef` is supplied, each CURRENT message is resolved
 * through it by identity, so the map is correct regardless of how many splices
 * happened. The positional `entryIds` path is kept for pre-mutation callers
 * (those that legitimately align to the original `event.messages`).
 */
export function buildPiMessageIdByIndex(
	messages: PiAgentMessage[],
	entryIds: readonly (string | undefined)[] | null,
	includeMessageIdFallback = false,
	entryIdByRef?: ReadonlyMap<object, string> | null,
): PiMessageIdByIndex {
	const ids = new Map<number, string>();
	for (let index = 0; index < messages.length; index += 1) {
		// Reference-identity resolution takes precedence: correct even after the
		// array was spliced since strictEntryIds was computed.
		if (entryIdByRef) {
			const msg = messages[index];
			const byRef =
				msg && typeof msg === "object"
					? entryIdByRef.get(msg as object)
					: undefined;
			if (typeof byRef === "string") {
				ids.set(index, byRef);
				continue;
			}
			// CRITICAL: when a ref-map is supplied, a MISS must NOT fall back to
			// positional `entryIds[index]`. The ref-map is built against the
			// CURRENT (post-commit/post-splice) array; `entryIds` is the stale
			// pass-start positional array, so after a splice index N no longer
			// points at the same message and the positional id would anchor the
			// WRONG message. The only legitimate ref-map misses are injection's
			// synthetic m[0]/m[1] prepends and commit-cloned messages with no real
			// SessionEntry id — both must resolve to "unmapped" so the consumer
			// degrades safely (replay-only / no fresh anchor) rather than mis-anchor.
			// The own-`.id` fallback below IS splice-safe (reads the current
			// object's own id, not a positional lookup) so it stays for replay
			// callers (includeMessageIdFallback=true).
			if (includeMessageIdFallback) {
				const messageId = (messages[index] as { id?: unknown } | undefined)?.id;
				if (typeof messageId === "string") {
					ids.set(index, messageId);
				}
			}
			continue;
		}
		// No ref-map (pre-mutation callers that legitimately align to the original
		// event.messages): positional entryIds is authoritative.
		const entryId = entryIds?.[index];
		if (typeof entryId === "string") {
			ids.set(index, entryId);
			continue;
		}
		if (includeMessageIdFallback) {
			const messageId = (messages[index] as { id?: unknown } | undefined)?.id;
			if (typeof messageId === "string") {
				ids.set(index, messageId);
			}
		}
		// Fresh anchors deliberately do not use AgentMessage.id: Pi's context
		// messages may carry transient wrapper ids that are not SessionEntry ids.
		// Existing anchors may still replay through that fallback for backward
		// compatibility when includeMessageIdFallback=true.
	}
	return ids;
}
