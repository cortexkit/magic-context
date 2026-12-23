import {
    readReplayEnvelope,
    updateReplayDocument,
} from "../../features/magic-context/storage-replay-document";
import {
    getTagById,
    getTagNumberByMessageId,
    getToolTagNumberByOwner,
    markTagsCompactedByMessageIds,
} from "../../features/magic-context/storage-tags";
import type { HostRowReclaim } from "../../hooks/magic-context/host-served-rows";
import { isSentinel } from "../../hooks/magic-context/sentinel";
import type { MessageLike } from "../../hooks/magic-context/tag-messages";
import { isRecord } from "../../shared/record-type-guard";
import type { Database } from "../../shared/sqlite";
import type { V2Message } from "../hooks/types";
import type { StoreRow } from "../store-reader";
import { isCutOffAnswer } from "./restore";

/**
 * How the rows a host checkpoint hides are rendered when an answer in them was
 * cut off by the provider.
 *
 * From 2.3.0 on, OpenCode never sends the unfinished part of such an answer
 * again (see `restoreRow`). Magic Context used to put it back after a
 * checkpoint, so sessions compacted by an older release have it in requests
 * already sent, and taking it out changes the cached prefix. Which rendering a
 * session's rows get is therefore recorded, per stretch of host `seq`:
 *
 * - `whole`: every part is served, as older releases did and as hosts before
 *   2.3.0 do themselves.
 * - `trimmed`: rendered whole, then the unfinished parts are taken out inside
 *   the shared transform. A `whole` stretch becomes `trimmed` on the first pass
 *   that may rewrite the whole prefix. The rows keep their old rendering as
 *   transform input so that part positions, tags and the saved last-good
 *   request still match.
 * - `host`: rendered the way the host itself renders the row.
 *
 * A row no stretch covers is `whole`: only a release without this record can
 * have restored it. The record is what counts afterwards, not the version of the
 * host that happens to run, so changing the host never changes a row already
 * sent.
 */
export type CutOffRendering = "whole" | "trimmed" | "host";

/** Rows after the previous span and at or before `through` (host `seq`) get `rendering`. */
export interface CutOffSpan {
    through: number;
    rendering: CutOffRendering;
}

// Its own namespace in the per-session replay document, so no schema change is
// needed; releases without this record keep unknown namespaces unread. A fork
// copies its parent's rows with their `seq`, so an inherited record stays true.
const namespace = "cutOffRows";

const RENDERINGS: ReadonlySet<unknown> = new Set(["whole", "trimmed", "host"]);

function decode(value: unknown): CutOffSpan[] {
    if (!Array.isArray(value)) return [];
    const spans: CutOffSpan[] = [];
    for (const entry of value) {
        if (
            !isRecord(entry) ||
            !Number.isSafeInteger(entry.through) ||
            !RENDERINGS.has(entry.rendering) ||
            (entry.through as number) <= (spans.at(-1)?.through ?? -1)
        )
            return [];
        spans.push({
            through: entry.through as number,
            rendering: entry.rendering as CutOffRendering,
        });
    }
    return spans;
}

/** Join neighbours with one rendering, and leave out what the default already says. */
function normalize(spans: readonly CutOffSpan[]): CutOffSpan[] {
    const joined: CutOffSpan[] = [];
    for (const span of spans) {
        if (joined.at(-1)?.rendering === span.rendering) joined.pop();
        joined.push(span);
    }
    while (joined.at(-1)?.rendering === "whole") joined.pop();
    return joined;
}

/** Turn every `whole` stretch up to `seq` into a `trimmed` one. */
function trimThrough(spans: readonly CutOffSpan[], seq: number): CutOffSpan[] {
    const all = [...spans];
    if (seq > (all.at(-1)?.through ?? -1)) all.push({ through: seq, rendering: "whole" });
    return all.flatMap((span, index): CutOffSpan[] => {
        if (span.rendering !== "whole" || (all[index - 1]?.through ?? -1) >= seq) return [span];
        if (span.through <= seq) return [{ ...span, rendering: "trimmed" }];
        return [{ through: seq, rendering: "trimmed" }, span];
    });
}

/** Limit the record to rows through `seq`, whatever it said about later ones. */
function clamp(spans: readonly CutOffSpan[], seq: number): CutOffSpan[] {
    const kept: CutOffSpan[] = [];
    for (const span of spans) {
        if (span.through >= seq) {
            if (seq > (kept.at(-1)?.through ?? -1)) kept.push({ ...span, through: seq });
            break;
        }
        kept.push(span);
    }
    return kept;
}

function update(
    db: Database,
    sessionID: string,
    change: (spans: CutOffSpan[]) => CutOffSpan[],
): boolean {
    return updateReplayDocument(db, sessionID, (doc) => {
        const current = decode(doc[namespace]);
        const next = normalize(change(current));
        if (JSON.stringify(next) === JSON.stringify(current)) return false;
        doc.version = 2;
        if (next.length > 0) doc[namespace] = next;
        else delete doc[namespace];
        return true;
    });
}

export function cutOffSpans(db: Database, sessionID: string): CutOffSpan[] {
    return decode(readReplayEnvelope(db, sessionID, "read")[namespace]);
}

function renderingAt(spans: readonly CutOffSpan[], seq: number): CutOffRendering {
    return spans.find((span) => seq <= span.through)?.rendering ?? "whole";
}

/** The rendering `restoreRow` gives each row of a session; the record is read once, when first needed. */
export function cutOffRenderer(
    db: () => Database,
    sessionID: string,
): (row: Pick<StoreRow, "type" | "data" | "seq">) => "host" | "whole" {
    let spans: CutOffSpan[] | undefined;
    return (row) => {
        if (!isCutOffAnswer(row)) return "host";
        spans ??= cutOffSpans(db(), sessionID);
        return renderingAt(spans, row.seq) === "host" ? "host" : "whole";
    };
}

/**
 * Whether this OpenCode leaves the unfinished part of a cut-off answer out of
 * its own requests. 2.0.22 to 2.2.x send it. An unknown or development version
 * is treated like the current release.
 */
export function hostLeavesOutCutOffParts(version: string | undefined): boolean {
    const release = version?.match(/^2\.(\d+)\.\d+(?:\+.*)?$/);
    return !release || Number(release[1]) >= 3;
}

/**
 * Called when the host starts a checkpoint. The rows after the previous
 * completed checkpoint were rendered by the host itself until now, so they keep
 * what this host does. Anything the record says beyond that previous checkpoint
 * is left from a checkpoint that failed or was reverted, and is replaced.
 */
export function recordCutOffCheckpoint(
    db: Database,
    sessionID: string,
    checkpoint: { previous: number | undefined; running: number; hostLeavesOut: boolean },
): boolean {
    const previous = checkpoint.previous ?? -1;
    return update(db, sessionID, (current) => {
        const spans = clamp(current, previous);
        // Rows a release without the record restored, if the record ends before them.
        if (previous > (spans.at(-1)?.through ?? -1))
            spans.push({ through: previous, rendering: "whole" });
        if (checkpoint.running > previous)
            spans.push({
                through: checkpoint.running,
                rendering: checkpoint.hostLeavesOut ? "host" : "whole",
            });
        return spans;
    });
}

/** Forget the removal for rows through `seq`: the history summary has taken their place. */
export function forgetCoveredCutOffRows(db: Database, sessionID: string, seq: number): boolean {
    return update(db, sessionID, (current) =>
        current.filter((span) => span.rendering !== "trimmed" || span.through > seq),
    );
}

/** Where the parts to take out are, in one message handed to the shared transform. */
export interface CutOffParts {
    seq: number;
    /** Call ids of the tool parts to take out. */
    calls: string[];
    /** Positions of the other parts to take out, counted without tool parts. */
    others: number[];
    /** Positions of the text parts to take out among all parts, as their tags name them. */
    texts: number[];
}

const CUT_OFF_PARTS = "cutOffParts";

/**
 * Take the positions `restoreRow` noted off the restored messages. They must not
 * reach the host, and `adaptPayload` needs them by message id.
 */
export function takeCutOffNotes(
    messages: readonly V2Message[],
): ReadonlyMap<string, NonNullable<V2Message["cutOff"]>> {
    const notes = new Map<string, NonNullable<V2Message["cutOff"]>>();
    for (const message of messages) {
        if (message.cutOff && message.id) notes.set(message.id, message.cutOff);
        delete message.cutOff;
    }
    return notes;
}

/** Non-enumerable, so neither the request nor the saved copy's digests see it. */
export function markCutOffParts(info: object, parts: CutOffParts): void {
    Object.defineProperty(info, CUT_OFF_PARTS, {
        value: parts,
        enumerable: false,
        configurable: true,
    });
}

function cutOffParts(info: object): CutOffParts | undefined {
    return (info as Record<string, unknown>)[CUT_OFF_PARTS] as CutOffParts | undefined;
}

/**
 * Take the noted parts out. Before this runs, the transform only removes whole
 * tool parts, so counting the others without tool parts still finds them. No
 * empty text is left in their place: the replay of a saved request refuses it
 * for most providers.
 */
function removeParts(message: MessageLike, cut: CutOffParts): boolean {
    let other = -1;
    const kept = message.parts.filter((part) => {
        if (isRecord(part) && part.type === "tool")
            return typeof part.callID !== "string" || !cut.calls.includes(part.callID);
        other += 1;
        return !cut.others.includes(other);
    });
    const changed = kept.length < message.parts.length;
    message.parts = kept;
    return changed;
}

/**
 * Retire the active tags of removed parts, and any drop queued for them: they
 * stand nowhere in the request any more. A tag already dropped keeps its status,
 * because replaying that drop also decides how reasoning next to it is served.
 */
function retireTags(db: Database, sessionID: string, messageID: string, cut: CutOffParts): void {
    const active = [
        ...cut.calls.map((call) => getToolTagNumberByOwner(db, sessionID, call, messageID)),
        ...cut.texts.map((index) =>
            getTagNumberByMessageId(db, sessionID, `${messageID}:p${index}`),
        ),
    ].filter(
        (number): number is number =>
            number !== null && getTagById(db, sessionID, number)?.status === "active",
    );
    if (active.length > 0)
        markTagsCompactedByMessageIds(db, sessionID, [messageID], new Set(active));
}

/**
 * Take the unfinished parts out of rows an older release put back whole.
 * `permitted` is the transform's permission to rewrite the whole prefix: only
 * such a pass starts the removal, and only on a host that would not send the
 * parts itself. Every later pass repeats it. Undefined when nothing on this
 * pass needs it.
 */
export function reclaimCutOffRows(
    db: Database,
    sessionID: string,
    messages: MessageLike[],
    permitted: boolean,
    hostLeavesOut: boolean,
): HostRowReclaim | undefined {
    const rows = messages.flatMap((message) => {
        const cut = cutOffParts(message.info);
        return cut && typeof message.info.id === "string"
            ? [{ message, id: message.info.id, cut }]
            : [];
    });
    if (rows.length === 0) return undefined;
    const spans = cutOffSpans(db, sessionID);
    const starts =
        permitted &&
        hostLeavesOut &&
        rows.some(({ cut }) => renderingAt(spans, cut.seq) === "whole");
    const edits: MessageLike[] = [];
    const removed: typeof rows = [];
    for (const row of rows) {
        const whole = renderingAt(spans, row.cut.seq) === "whole";
        if (whole && !starts) continue;
        removed.push(row);
        if (removeParts(row.message, row.cut) && whole) edits.push(row.message);
        // Later steps put a placeholder into a message with nothing left, and the
        // host sends no message at all here. An edit whose message is gone counts
        // as one in front of all newer thinking.
        const index = messages.indexOf(row.message);
        if (index >= 0 && row.message.parts.every(isSentinel)) messages.splice(index, 1);
    }
    return {
        edits,
        hasDecisions: starts,
        record(doc) {
            if (!starts) return false;
            const current = decode(doc[namespace]);
            const joined = normalize(trimThrough(current, Math.max(...rows.map((r) => r.cut.seq))));
            if (JSON.stringify(joined) === JSON.stringify(current)) return false;
            doc.version = 2;
            doc[namespace] = joined;
            return true;
        },
        markRetired() {},
        settle() {
            try {
                for (const { id, cut } of removed) retireTags(db, sessionID, id, cut);
            } catch {
                // The tags change no request. The next pass tries again.
            }
        },
    };
}

/** Both reclaims as one, for the single hook the shared transform calls. */
export function joinReclaims(first: HostRowReclaim, second?: HostRowReclaim): HostRowReclaim {
    if (!second) return first;
    return {
        edits: [...first.edits, ...second.edits],
        hasDecisions: first.hasDecisions || second.hasDecisions,
        record(doc) {
            const changed = first.record(doc);
            return second.record(doc) || changed;
        },
        markRetired() {
            first.markRetired();
            second.markRetired();
        },
        settle() {
            first.settle?.();
            second.settle?.();
        },
    };
}
