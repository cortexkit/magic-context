import { getActiveTagsBySession } from "@magic-context/core/features/magic-context/storage-tags";
import {
	getRawSessionTagKeysThrough,
	type RawMessageOutline,
	type RawSessionTagKeys,
} from "@magic-context/core/hooks/magic-context/read-session-chunk";
import type { Database } from "@magic-context/core/shared/sqlite";

/**
 * The raw-message keys that decide which tags a new summary drops, for the
 * branch up to `through`. Selects the same active tags as reading the whole
 * branch, but reads only the messages from `from` on (the summary's own) and
 * the older ones that still own an active tag. Oh My Pi keeps old bodies on
 * disk and loads one for good when it is read, so reading the whole branch
 * after every summary made its next compaction serialize the whole session.
 */
export async function readPiCompartmentTagKeys(
	db: Database,
	sessionId: string,
	outline: readonly RawMessageOutline[] | undefined,
	from: number,
	through: number,
): Promise<RawSessionTagKeys> {
	const readAll = () => getRawSessionTagKeysThrough(sessionId, through, { db });
	if (!outline) return readAll();
	const rows = outline.filter((row) => row.ordinal <= through);
	const indexById = new Map(rows.map((row, index) => [row.id, index]));
	const ordinals = new Set<number>();
	for (const row of rows) if (row.ordinal >= from) ordinals.add(row.ordinal);
	const olderCalls: Array<{ callId: string; owner: string }> = [];
	for (const tag of getActiveTagsBySession(db, sessionId)) {
		const owner =
			tag.type === "tool"
				? tag.toolOwnerMessageId
				: tag.messageId.replace(/:(?:p|file)\d+$/, "");
		// A tool tag without an owner matches its call id anywhere on the branch.
		if (owner === null) return readAll();
		const index = indexById.get(owner);
		const row = index === undefined ? undefined : rows[index];
		if (index === undefined || !row || row.ordinal >= from) continue;
		ordinals.add(row.ordinal);
		if (tag.type !== "tool") continue;
		olderCalls.push({ callId: tag.messageId, owner });
		// When a call id is reused, only the result places the later call.
		for (let next = index + 1; next < rows.length; next++) {
			const result = rows[next];
			if (!result?.resultCallIds?.includes(tag.messageId)) continue;
			ordinals.add(result.ordinal);
			break;
		}
	}
	const keys = await getRawSessionTagKeysThrough(sessionId, through, {
		db,
		selection: { outline: rows, ordinals },
	});
	// A message left out can still name an older owner: when a call id is used
	// three times and the second call never got a result, only the third call
	// points back at the second.
	return olderCalls.every(({ callId, owner }) =>
		keys.toolObservations.get(callId)?.has(owner),
	)
		? keys
		: readAll();
}
