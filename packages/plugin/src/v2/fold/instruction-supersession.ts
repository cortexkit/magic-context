import {
    type ReplayDocument,
    readReplayEnvelope,
    updateReplayDocument,
} from "../../features/magic-context/storage-replay-document";
import {
    type HostRowReclaim,
    hostInstructionRow,
    instructionRowSource,
    markRetiredInstructionRow,
} from "../../hooks/magic-context/host-served-rows";
import type { MessageLike } from "../../hooks/magic-context/tag-messages";
import { sessionLog } from "../../shared/logger";
import type { Database } from "../../shared/sqlite";
import type { StoreRow } from "../store-reader";
import { supersededInstructionIDs } from "./code-mode-catalog";

const namespace = "instructionSupersession";
// Whether covered instruction rows (rows the history summary covers, which
// the transform still serves at the head of the request) follow the persisted
// decisions. Releases before this switch served every covered row, including
// rows retired while they were live, so it is turned on only on a pass that
// may rewrite the whole prefix, and every later pass reads it. Its own
// namespace in the per-session replay document, so no schema change is needed.
const coveredNamespace = "coveredInstructionSupersession";
// Whether rows the context hook restored from the host's store follow the
// decisions by the stored row they came from (see markInstructionRowSource).
// Turned on like the switch above, and for the same reason.
const coveredSourceNamespace = "coveredInstructionSource";

function decode(value: unknown): Set<string> {
    if (value === undefined) return new Set();
    if (!Array.isArray(value) || !value.every((id) => typeof id === "string" && id.length > 0))
        throw new Error("Invalid instruction supersession replay state");
    return new Set(value);
}

const coveredOn = (value: unknown) =>
    typeof value === "object" && value !== null && (value as { on?: unknown }).on === true;

export function retiredLiveInstructionIDs(db: Database, sessionID: string): Set<string> {
    return decode(readReplayEnvelope(db, sessionID)[namespace]);
}

// The ids of rows a completed host checkpoint has taken over leave the set
// above, which keeps it small. Those rows can come back: a committed revert to
// a message before the checkpoint deletes the checkpoint, and the host serves
// the surviving rows again. The plugin left them out of every request since it
// retired them, so it has to keep leaving them out. Instead of their ids it
// keeps one host `seq`: every marked instruction update row (see
// isMarkedInstructionUpdate) at or before it stays retired. The value only
// grows, except when a committed revert removes the rows above a point; then
// it is lowered to the last row the revert kept, so a row the host writes
// later at a reused `seq` is never covered. The `seq` space belongs to one
// session, so the value names its session; a value copied into another
// session (a fork seeded from its parent's state) is never applied there.
const throughNamespace = "instructionSupersessionThrough";

type RetiredThrough = { kind: "absent" } | { kind: "foreign" } | { kind: "own"; through: number };

function decodeThrough(value: unknown, sessionID: string): RetiredThrough {
    if (value === undefined) return { kind: "absent" };
    const { session, through } = (value ?? {}) as { session?: unknown; through?: unknown };
    if (
        typeof session !== "string" ||
        session.length === 0 ||
        typeof through !== "number" ||
        !Number.isSafeInteger(through) ||
        through < -1
    )
        throw new Error("Invalid instruction supersession replay state");
    return session === sessionID ? { kind: "own", through } : { kind: "foreign" };
}

// A committed revert whose lowering could not be saved (the replay document
// write failed) keeps the lowered value here, per database and session, until
// a later write succeeds. Every reader in this process applies it, so a row
// the host writes later at a reused `seq` is served even while the stored
// value is still too high. It does not survive a restart.
const pendingLowerings = new WeakMap<Database, Map<string, { through: number }>>();

function pendingLowering(db: Database, sessionID: string) {
    return pendingLowerings.get(db)?.get(sessionID);
}

function setPendingLowering(db: Database, sessionID: string, through: number) {
    let sessions = pendingLowerings.get(db);
    if (!sessions) pendingLowerings.set(db, (sessions = new Map()));
    sessions.set(sessionID, { through });
}

function clearPendingLowering(db: Database, sessionID: string, pending: { through: number }) {
    const sessions = pendingLowerings.get(db);
    // Only the entry that was saved; a newer revert may have replaced it.
    if (sessions?.get(sessionID) === pending) sessions.delete(sessionID);
}

function readThrough(db: Database, sessionID: string): RetiredThrough {
    const stored = decodeThrough(readReplayEnvelope(db, sessionID)[throughNamespace], sessionID);
    const pending = pendingLowering(db, sessionID);
    return stored.kind === "own" && pending && pending.through < stored.through
        ? { kind: "own", through: pending.through }
        : stored;
}

/** The `seq` through which this session's marked instruction update rows stay retired; -1 for none. */
export function liveRetiredInstructionThrough(db: Database, sessionID: string): number {
    const value = readThrough(db, sessionID);
    return value.kind === "own" ? value.through : -1;
}

/** Whether the stored `seq` alone keeps a row retired, so no checkpoint record has to list it. */
export function retiredByStoredSequence(db: Database, sessionID: string) {
    const through = liveRetiredInstructionThrough(db, sessionID);
    return (row: SupersessionRow) => isRetiredThrough(row, through);
}

function isRetiredThrough(row: SupersessionRow, through: number): boolean {
    return row.seq <= through && isMarkedInstructionUpdate(row);
}

// Counts the committed reverts seen per database and session. A pass reads
// its rows and the stored value before its record is saved, and a revert can
// commit in between; a reclaim built before such a commit must not raise the
// value from rows the revert may have deleted.
const revertCounts = new WeakMap<Database, Map<string, number>>();

function revertCount(db: Database, sessionID: string): number {
    return revertCounts.get(db)?.get(sessionID) ?? 0;
}

/**
 * After a committed revert: no row after `before` (the `seq` of the last row
 * the revert kept, null when it kept none) is covered any more. When the
 * replay document cannot be written, the lowered value is kept in this
 * process and applied by every reader until retryRetiredInstructionLowering
 * saves it; the failure is logged once. False when it is still unsaved.
 */
export function lowerRetiredInstructionThrough(
    db: Database,
    sessionID: string,
    before: number | null,
): boolean {
    let sessions = revertCounts.get(db);
    if (!sessions) revertCounts.set(db, (sessions = new Map()));
    sessions.set(sessionID, revertCount(db, sessionID) + 1);
    return saveLowering(db, sessionID, before);
}

function saveLowering(db: Database, sessionID: string, before: number | null): boolean {
    const pending = pendingLowering(db, sessionID);
    const limit = Math.min(before ?? -1, pending?.through ?? Number.POSITIVE_INFINITY);
    let failure: unknown = "the replay document could not be written";
    let saved = false;
    try {
        saved = updateReplayDocument(db, sessionID, (doc) => {
            const current = decodeThrough(doc[throughNamespace], sessionID);
            if (current.kind !== "own" || current.through <= limit) return false;
            doc.version = 2;
            doc[throughNamespace] = { session: sessionID, through: limit };
            return true;
        });
    } catch (error) {
        failure = error;
    }
    if (saved) {
        if (pending) clearPendingLowering(db, sessionID, pending);
        return true;
    }
    if (pending?.through !== limit) {
        setPendingLowering(db, sessionID, limit);
        sessionLog(
            sessionID,
            "committed revert: retired instruction rows kept lowered in memory until saved:",
            failure,
        );
    }
    return false;
}

/** Try again to save a committed revert's lowering that could not be saved; never throws. */
export function retryRetiredInstructionLowering(db: Database, sessionID: string): void {
    const pending = pendingLowering(db, sessionID);
    if (pending) saveLowering(db, sessionID, pending.through);
}

export function coveredInstructionSupersessionOn(db: Database, sessionID: string): boolean {
    return coveredOn(readReplayEnvelope(db, sessionID)[coveredNamespace]);
}

// The instruction rows a checkpoint record without the covered-row coordinate
// (as 0.49.95 and 0.49.96 wrote them) left out of requests without recording
// them as retired: every system row through `through`, and the rows in `ids`.
// It is a fact about what this release sent, written once a request was sent
// that way, and from then on no checkpoint record is consulted for those rows.
// Records of this release are replaced, can fail or go missing, and a fact
// worked out from them again on every pass changed when they did. Its own
// namespace in the per-session replay document, so no schema change is needed;
// older releases keep unknown namespaces and never read this one.
const leftOutNamespace = "legacyCheckpointInstructionsLeftOut";

export interface InstructionsLeftOut {
    through: number;
    ids: string[];
}

function decodeLeftOut(value: unknown): InstructionsLeftOut | undefined {
    if (typeof value !== "object" || value === null) return undefined;
    const { through, ids } = value as { through?: unknown; ids?: unknown };
    if (
        typeof through !== "number" ||
        !Number.isSafeInteger(through) ||
        through < -1 ||
        !Array.isArray(ids) ||
        !ids.every((id) => typeof id === "string" && id.length > 0)
    )
        return undefined;
    return { through, ids: [...ids] };
}

/** The rows an old checkpoint record left out, once a request sent that way is recorded. */
export function instructionsLeftOut(
    db: Database,
    sessionID: string,
): InstructionsLeftOut | undefined {
    let doc: ReturnType<typeof readReplayEnvelope>;
    try {
        doc = readReplayEnvelope(db, sessionID, "read");
    } catch {
        // An unreadable document cannot be written either; the pass works the
        // value out from the checkpoint record, as before it was recorded.
        return undefined;
    }
    return decodeLeftOut(doc[leftOutNamespace]);
}

/** Both values together: what either left out stays out. */
export function mergeInstructionsLeftOut(
    a: InstructionsLeftOut | undefined,
    b: InstructionsLeftOut,
): InstructionsLeftOut {
    return {
        through: Math.max(a?.through ?? -1, b.through),
        ids: [...new Set([...(a?.ids ?? []), ...b.ids])],
    };
}

/** Whether `next` leaves out a row `current` does not (or `current` is not recorded yet). */
export function raisesInstructionsLeftOut(
    current: InstructionsLeftOut | undefined,
    next: InstructionsLeftOut,
): boolean {
    if (!current) return true;
    const ids = new Set(current.ids);
    return next.through > current.through || next.ids.some((id) => !ids.has(id));
}

/**
 * Records `value`, merged with what is already recorded; the value is never
 * lowered. False when the session's replay document cannot be written.
 */
export function recordInstructionsLeftOut(
    db: Database,
    sessionID: string,
    value: InstructionsLeftOut,
): boolean {
    return updateReplayDocument(db, sessionID, (doc) => {
        const current = decodeLeftOut(doc[leftOutNamespace]);
        if (current && !raisesInstructionsLeftOut(current, value)) return false;
        doc.version = 2;
        doc[leftOutNamespace] = mergeInstructionsLeftOut(current, value);
        return true;
    });
}

/** Whether `row` is one of the rows `leftOut` names. */
export function isLeftOutInstruction(
    leftOut: InstructionsLeftOut | undefined,
    row: { type: string; id: string; seq: number },
): boolean {
    return (
        !!leftOut &&
        row.type === "system" &&
        (row.seq <= leftOut.through || leftOut.ids.includes(row.id))
    );
}

let coveredSupersessionEnabled = true;

/** False only in tests that reproduce the serving of releases before covered rows followed supersession. */
export function setCoveredInstructionSupersessionEnabledForTests(value: boolean): void {
    coveredSupersessionEnabled = value;
}

export type SupersessionRow = StoreRow;

function isMarkedInstructionUpdate(row: SupersessionRow): boolean {
    const metadata = row.data.metadata;
    if (typeof metadata !== "object" || metadata === null || !("instructionSources" in metadata))
        return false;
    const sources = metadata.instructionSources;
    return (
        row.type === "system" &&
        "notice" in metadata &&
        metadata.notice === "instructions" &&
        Array.isArray(sources) &&
        sources.length > 0 &&
        sources.every((source) => typeof source === "string" && source.length > 0)
    );
}

/**
 * Persisted instruction-retirement decisions use store identity, never
 * instruction text. `covered` holds the instruction rows the history summary
 * covers that this pass serves at the head of the request; they are older
 * than every row in `messages` and follow the same decisions, once the
 * session's switch is on. `permitted` is the transform's whole-prefix rewrite
 * permission (canEditWholePrefix): only such a pass selects new retirements
 * or turns the switch on; every other pass replays the persisted decisions.
 * `folded` maps the ids of retired rows the session's completed checkpoint has
 * taken over to their host `seq` (Infinity when the row is gone).
 * `localCheckpointSequence` is `checkpointSequence` when that checkpoint is a
 * local one (see isLocalCheckpoint): only then did its rendered instructions
 * take over every marked row before it.
 */
export function reclaimInstructionRows(
    db: Database,
    sessionID: string,
    messages: MessageLike[],
    permitted: boolean,
    folded: ReadonlyMap<string, number> = new Map(),
    covered: readonly MessageLike[] = [],
    checkpointSequence?: number,
    checkpointCoveredThrough?: number,
    localCheckpointSequence?: number,
): HostRowReclaim {
    const builtAfterReverts = revertCount(db, sessionID);
    const inferredRow = (message: MessageLike) =>
        hostInstructionRow(message.info) as SupersessionRow | undefined;
    const sourceRow = (message: MessageLike) =>
        instructionRowSource(message.info) as SupersessionRow | undefined;
    const hasCovered = coveredSupersessionEnabled && covered.length > 0;
    let envelope: ReplayDocument | undefined;
    if (hasCovered || messages.some((message) => inferredRow(message) ?? sourceRow(message)))
        // An error here refuses the pass: without the document it cannot be known which
        // rows, and by which rule, the last request left out.
        envelope = readReplayEnvelope(db, sessionID);
    else if (checkpointSequence !== undefined) {
        try {
            envelope = readReplayEnvelope(db, sessionID);
        } catch {
            // Without an instruction row, no byte of this pass depends on the document.
        }
    }
    // Releases before this switch knew a restored row only by the row found again by
    // text and order. That fails when several rows have the same text, and then a
    // retired row was sent. Keep those bytes until a pass that may rewrite the whole
    // prefix turns the switch on. That pass already uses the exact row for every
    // restored row, covered or not: the summary may come to cover a row on this pass,
    // and the next pass then restores it as covered.
    const useSource = coveredOn(envelope?.[coveredSourceNamespace]);
    const switchSource =
        permitted &&
        coveredSupersessionEnabled &&
        envelope !== undefined &&
        !useSource &&
        (hasCovered || localCheckpointSequence !== undefined);
    const instructionRows = (list: readonly MessageLike[]) =>
        list.flatMap((message) => {
            const inferred = inferredRow(message);
            const source = useSource || switchSource ? sourceRow(message) : undefined;
            const row = source ?? inferred;
            return row ? [{ message, row, inferred }] : [];
        });
    const coveredRows = hasCovered ? instructionRows(covered) : [];
    const liveRows = instructionRows(messages);
    const rows = [...coveredRows, ...liveRows];
    const coveredMessages = new Set(coveredRows.map(({ message }) => message));
    // A copy: the rows the stored `seq` covers are added to it below.
    const retired = decode(rows.length ? envelope?.[namespace] : undefined);
    let stored: RetiredThrough = { kind: "foreign" };
    if (rows.length) stored = readThrough(db, sessionID);
    else if (checkpointSequence !== undefined) {
        try {
            stored = readThrough(db, sessionID);
        } catch {
            // Nothing on this pass depends on the value; an unreadable
            // document is left for a pass that serves instruction rows.
        }
    }
    const through = stored.kind === "own" ? stored.through : -1;
    for (const { row } of rows) if (isRetiredThrough(row, through)) retired.add(row.id);
    const coveredFollowed =
        rows.length > 0 &&
        (coveredRows.length > 0 || permitted) &&
        coveredOn(envelope?.[coveredNamespace]);
    // The first pass that may rewrite the whole prefix and carries instruction
    // rows turns the switch on, whether or not they are covered yet: a row
    // this pass retires while uncovered becomes a covered row on a later pass
    // that may not, and must stay retired there. Until then covered rows are
    // served as earlier releases served them, so no other pass changes their
    // bytes.
    const switchCovered =
        permitted && rows.length > 0 && !coveredFollowed && coveredSupersessionEnabled;
    const selected = permitted
        ? supersededInstructionIDs(rows.map(({ row }) => row))
        : new Set<string>();
    // Completing a host checkpoint re-renders the system prompt from the
    // current instructions. Retire the now-redundant updates only on a pass
    // that may also remove any signed thinking whose prefix they were in.
    if (permitted && checkpointSequence !== undefined) {
        for (const { row } of rows) {
            if (
                row.seq < checkpointSequence &&
                (isMarkedInstructionUpdate(row) ||
                    (checkpointCoveredThrough !== undefined && row.seq <= checkpointCoveredThrough))
            )
                selected.add(row.id);
        }
    }
    const newlyRetired = new Set([...selected].filter((id) => !retired.has(id)));
    const omitted = new Set([...retired, ...newlyRetired]);
    const omits = (message: MessageLike, id: string) =>
        omitted.has(id) && (!coveredMessages.has(message) || coveredFollowed || switchCovered);
    // The stored `seq` may only cover rows this pass leaves out of the
    // request: a marked row it still serves keeps every value written below
    // under that row's `seq`, so writing it never changes a later request.
    let servedFrom = Number.POSITIVE_INFINITY;
    for (const { message, row } of rows) {
        if (isMarkedInstructionUpdate(row) && !omits(message, row.id))
            servedFrom = Math.min(servedFrom, row.seq);
    }
    const coverable = (seq: number) => Math.min(seq, servedFrom - 1);
    // Before the stored `seq` existed, releases pruned the ids a checkpoint
    // took over without keeping a `seq` for them. Every marked row before a
    // completed local checkpoint was taken over by it, so a session without a
    // stored `seq` gets one from such a checkpoint, once. A checkpoint the
    // host wrote with the provider's own compaction restates nothing, so it
    // gives no value.
    const initialThrough =
        stored.kind === "absent" && localCheckpointSequence !== undefined
            ? Math.max(-1, coverable(localCheckpointSequence - 1))
            : undefined;
    const edits: MessageLike[] = [];
    for (const { message, row, inferred } of rows) {
        // The exact row can differ from the one found by text and order. Then turning
        // the switch on takes the message out of the request or puts it back.
        const omissionChanged =
            switchSource &&
            row.id !== inferred?.id &&
            omits(message, row.id) !==
                (inferred !== undefined &&
                    (!coveredMessages.has(message) || coveredFollowed) &&
                    (retired.has(inferred.id) || isRetiredThrough(inferred, through)));
        if (omissionChanged && message.parts.length > 0) edits.push(message);
        if (!omits(message, row.id)) continue;
        const firstApplication =
            newlyRetired.has(row.id) || (coveredMessages.has(message) && switchCovered);
        if (firstApplication && !omissionChanged && message.parts.length > 0) edits.push(message);
        // Empty the row in place rather than removing it. On some Anthropic models
        // a thinking block's signature covers every byte before it, so removing
        // this row invalidates later thinking. The transform still needs the
        // row's position to find and strip that thinking. The payload bridge
        // leaves the emptied row out of the request.
        message.parts = [];
    }
    const decisions = newlyRetired.size > 0 || switchCovered || switchSource;
    // A lowering a committed revert could not save yet applies to any value
    // written below, so this pass cannot write the old, higher value back.
    const pending = pendingLowering(db, sessionID);
    // The `seq` record() last wrote, so settle() raises only that value and
    // never one a revert lowered in the meantime.
    let wrote: number | undefined;
    return {
        edits,
        hasDecisions: decisions,
        record(doc) {
            if (!decisions) return false;
            const current = decode(doc[namespace]);
            const sourceChanged = switchSource && !coveredOn(doc[coveredSourceNamespace]);
            if (sourceChanged) {
                doc.version = 2;
                doc[coveredSourceNamespace] = { on: true };
            }
            if (
                [...newlyRetired].every((id) => current.has(id)) &&
                (!switchCovered || coveredOn(doc[coveredNamespace]))
            )
                return sourceChanged;
            const storedNow = decodeThrough(doc[throughNamespace], sessionID);
            let nextThrough =
                storedNow.kind === "own"
                    ? Math.min(storedNow.through, pending?.through ?? Number.POSITIVE_INFINITY)
                    : undefined;
            // The ids the checkpoint took over leave the set; the stored `seq`
            // keeps them retired should the checkpoint be reverted. After a
            // revert committed since this reclaim was built, those rows may be
            // gone and their `seq` reused: keep the ids and leave the value
            // as it is; the next pass decides on fresh rows.
            let dropped = -1;
            if (revertCount(db, sessionID) === builtAfterReverts) {
                for (const [id, seq] of folded) {
                    if (current.delete(id) && Number.isFinite(seq))
                        dropped = Math.max(dropped, seq);
                }
            }
            for (const id of newlyRetired) current.add(id);
            if (coverable(dropped) >= 0)
                nextThrough = Math.max(nextThrough ?? -1, coverable(dropped));
            doc.version = 2;
            doc[namespace] = [...current];
            if (switchCovered) doc[coveredNamespace] = { on: true };
            wrote = undefined;
            if (
                nextThrough !== undefined &&
                (storedNow.kind !== "own" || nextThrough !== storedNow.through)
            ) {
                doc[throughNamespace] = { session: sessionID, through: nextThrough };
                wrote = nextThrough;
            }
            return true;
        },
        markRetired() {
            // record()'s update is saved, and the value it wrote included
            // the lowering that was still unsaved.
            if (pending && wrote !== undefined) clearPendingLowering(db, sessionID, pending);
            for (const { message, row } of rows) {
                if (omits(message, row.id)) markRetiredInstructionRow(message.info);
            }
        },
        settle() {
            // The value taken from the checkpoint changes no request, so its
            // write is not one of the pass's decisions: a failure never
            // refuses the pass, and a later pass tries again. Nothing is
            // written after a revert committed since this reclaim was built:
            // the checkpoint it read may be gone.
            if (initialThrough === undefined || revertCount(db, sessionID) !== builtAfterReverts)
                return;
            const initial = initialThrough;
            let failure: unknown = "the replay document could not be written";
            try {
                const saved = updateReplayDocument(db, sessionID, (doc) => {
                    const now = decodeThrough(doc[throughNamespace], sessionID);
                    const raisable =
                        now.kind === "absent" ||
                        (now.kind === "own" &&
                            wrote !== undefined &&
                            now.through === wrote &&
                            wrote < initial);
                    if (!raisable) return false;
                    doc.version = 2;
                    doc[throughNamespace] = { session: sessionID, through: initial };
                    return true;
                });
                if (saved) return;
            } catch (error) {
                failure = error;
            }
            let logged = initialFailuresLogged.get(db);
            if (!logged) initialFailuresLogged.set(db, (logged = new Set()));
            if (logged.has(sessionID)) return;
            logged.add(sessionID);
            sessionLog(
                sessionID,
                "retired instruction rows: value from the checkpoint not saved; a later pass tries again:",
                failure,
            );
        },
    };
}

// Sessions whose failed write of the value taken from the checkpoint was
// already logged, so a store that keeps failing logs it once per session.
const initialFailuresLogged = new WeakMap<Database, Set<string>>();
