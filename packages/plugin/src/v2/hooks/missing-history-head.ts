import { hasCompleteCachedM0M1 } from "../../hooks/magic-context/inject-compartments";
import { readPersistedLkgUntaggedInputIds } from "../../hooks/magic-context/lkg-recovery-prefix";
import { isAssistantTextEmptyAfterLegacyTagCleanup } from "../../hooks/magic-context/tag-content-primitives";
import { storedSubagentMode } from "../../plugin/subagent-tool-policy";
import type { Database } from "../../shared/sqlite";
import type { V2Message } from "./types";

/**
 * Whether the tagger gave this assistant row a tag when a request carried it: it
 * tags text that is more than copied tag marks, and a tool call that has a
 * result. `finished` holds the ids of the calls that have one.
 */
const taggable = (message: V2Message, finished: ReadonlySet<unknown>) =>
    message.content.some((part) =>
        part.type === "text"
            ? typeof part.text === "string" && !isAssistantTextEmptyAfterLegacyTagCleanup(part.text)
            : part.type === "tool-call" && finished.has(part.id),
    );

/**
 * Whether the last request of a session went out without the history head.
 * Older releases skipped the whole shared transform when the rows left after the
 * summaries held no user message, so such a request has two marks: no user
 * message in front of its answer, and no tag on the newest row it carried. The
 * transform tags every row it serves, so a request of this release never has the
 * second mark, and neither does one the state was already repaired on.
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
    const sent = newestFirst.slice(answer + 1);
    if (sent.some(({ role }) => role === "user")) return false;
    const finished = new Set(
        sent.flatMap(({ content }) =>
            content.filter(({ type }) => type === "tool-result").map(({ id }) => id),
        ),
    );
    const newest = sent.find(
        (message) => message.role === "assistant" && !!message.id && taggable(message, finished),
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
