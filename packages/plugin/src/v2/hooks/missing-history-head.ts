import { hasCompleteCachedM0M1 } from "../../hooks/magic-context/inject-compartments";
import { readPersistedLkgUntaggedInputIds } from "../../hooks/magic-context/lkg-recovery-prefix";
import { storedSubagentMode } from "../../plugin/subagent-tool-policy";
import type { Database } from "../../shared/sqlite";
import type { V2Message } from "./types";

/** Whether the transform gives this message a tag: it has text or a tool part. */
const taggable = (message: V2Message) =>
    message.content.some(
        (part) =>
            (part.type === "text" && typeof part.text === "string" && part.text.trim() !== "") ||
            part.type === "tool-call" ||
            part.type === "tool-result" ||
            part.type === "tool",
    );

/**
 * Whether the last request of a session behind a host checkpoint went out
 * without the history head. Older releases skipped the whole shared transform
 * when the rows left after the summaries held no user message, so such a request
 * has two marks: no user message in front of its answer, and no tag on the
 * newest row it carried. The transform tags every row it serves, so a request
 * of this release never has the second mark, and neither does one the state was
 * already repaired on.
 *
 * `messages` are the restored rows in order. What was written after the newest
 * answer (a new prompt) was in no request yet and does not count.
 *
 * Sessions whose rows can lack tags for another reason never match:
 * - compaction off: the caller asks only with compaction on, because without it
 *   no row is ever tagged;
 * - `ctx_reduce` not callable: rows are tagged all the same, only the `§N§` in
 *   the text is left out;
 * - a subagent gets no history head, so none can be missing;
 * - a session Magic Context has not rendered a head for yet has none stored,
 *   and its next pass is an ordinary first render.
 */
export function lastRequestLackedHistoryHead(
    db: Database,
    sessionID: string,
    messages: readonly V2Message[],
): boolean {
    const newestFirst = [...messages].reverse();
    const answer = newestFirst.findIndex(({ id, role }) => role === "assistant" && !!id);
    if (answer < 0) return false;
    const sent = newestFirst.slice(answer + 1);
    if (sent.some(({ role }) => role === "user")) return false;
    const newest = sent.find(
        (message) => message.role === "assistant" && !!message.id && taggable(message),
    )?.id;
    if (!newest) return false;
    if (storedSubagentMode(db, sessionID) !== false || !hasCompleteCachedM0M1(db, sessionID))
        return false;
    const tagged = db
        .prepare(
            "SELECT EXISTS (SELECT 1 FROM tags WHERE session_id = ? AND message_id >= ? AND message_id < ?) OR EXISTS (SELECT 1 FROM tags WHERE session_id = ? AND tool_owner_message_id = ?) AS found",
        )
        .get(sessionID, `${newest}:`, `${newest};`, sessionID, newest) as { found: number };
    // A replay of the last good request had the head but left new rows untagged.
    return !tagged.found && !readPersistedLkgUntaggedInputIds(db, sessionID).includes(newest);
}
