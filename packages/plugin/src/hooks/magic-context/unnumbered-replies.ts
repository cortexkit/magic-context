import { updateReplayDocument } from "../../features/magic-context/storage-replay-document";
import { isRecord } from "../../shared/record-type-guard";
import type { Database } from "../../shared/sqlite";
import type { MessageLike } from "./tag-messages";

const NAMESPACE = "unnumberedTexts";
/** Set to `1` to keep new replies as the model wrote them. Kept replies stay so without it. */
export const KEEP_UNNUMBERED_REPLIES_KEY = "keep_unnumbered_replies";
const sources = new WeakMap<MessageLike["info"], ReadonlySet<number>>();

/** Remember which texts of a reply the model wrote without a `§N§` number. */
export function markUnnumberedTexts(info: MessageLike["info"], parts: readonly number[]): void {
    if (parts.length) sources.set(info, new Set(parts));
}

export function isUnnumberedText(info: MessageLike["info"], partIndex: number): boolean {
    return sources.get(info)?.has(partIndex) === true;
}

/** Text positions count the text parts of a reply from 0. */
export interface UnnumberedReplies {
    has(messageId: string, textPosition: number): boolean;
    /** Serve these texts, which have never been in a request, without their numbers. */
    keep(messageId: string, textPositions: readonly number[]): void;
}

type KeptTexts = Record<string, number[]>;

/**
 * Replies that go back to the provider without a number, because the model wrote none.
 *
 * A provider that continues a stored thread (Anthropic message threads, a previous response
 * ID) compares its last reply with the same reply in the next request. A number that Magic
 * Context adds makes them different, and the full conversation must be sent again.
 *
 * The choice is made once, for the newest reply, and it is saved before its texts get tags.
 * A later change would alter bytes in front of cached and signed content. For the same
 * reason a reply that was served with a number keeps it. The choice belongs to the message
 * and the text position: a fork can use a tag number again, and a part index can change when
 * the host leaves an empty reasoning part out.
 */
export function openUnnumberedReplies(db: Database, sessionId: string): UnnumberedReplies {
    let kept: KeptTexts | undefined;
    const load = (): KeptTexts => {
        if (kept) return kept;
        const row = db
            .prepare(
                `SELECT CASE WHEN json_valid(trailing_blank_decisions) THEN json_extract(trailing_blank_decisions, '$.${NAMESPACE}') END AS texts FROM session_meta WHERE session_id=?`,
            )
            .get(sessionId) as { texts?: string | null } | undefined;
        kept = keptTexts(row?.texts ? JSON.parse(row.texts) : undefined);
        return kept;
    };
    return {
        has: (messageId, textPosition) => load()[messageId]?.includes(textPosition) === true,
        keep(messageId, textPositions) {
            const enabled = db
                .prepare("SELECT value FROM schema_migrations_meta WHERE key=?")
                .get(KEEP_UNNUMBERED_REPLIES_KEY) as { value?: string } | undefined;
            if (enabled?.value !== "1") return;
            // Without a saved choice, a later pass would add the number to served text.
            const saved = updateReplayDocument(db, sessionId, (doc) => {
                const texts = keptTexts(doc[NAMESPACE]);
                texts[messageId] = [...new Set([...(texts[messageId] ?? []), ...textPositions])];
                doc.version = 2;
                doc[NAMESPACE] = texts;
                return true;
            });
            if (saved) kept = undefined;
        },
    };
}

export function keptTexts(value: unknown): KeptTexts {
    if (!isRecord(value)) return {};
    return Object.fromEntries(
        Object.entries(value).filter(
            (entry): entry is [string, number[]] =>
                Array.isArray(entry[1]) && entry[1].every(Number.isSafeInteger),
        ),
    );
}
