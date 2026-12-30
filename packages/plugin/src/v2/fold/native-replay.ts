import { getLastCompartmentEndMessageId } from "../../features/magic-context/compartment-storage";
import { getOrCreateSessionMeta } from "../../features/magic-context/storage";
import { readSessionMeta } from "../../features/magic-context/storage-meta-session";
import {
    HOST_ORIGIN_NOTE_REPLAY_PREFIX,
    instructionRowSource,
} from "../../hooks/magic-context/host-served-rows";
import { knownTextJsonPieces } from "../../hooks/magic-context/known-texts";
import { loadPersistedLkgSlot } from "../../hooks/magic-context/lkg-persist";
import { getSlot } from "../../hooks/magic-context/lkg-slot";
import { HEAD_IDS } from "../hooks/payload";
import { restoreSessionOriginNotes, sessionOriginNoteOwner } from "../hooks/session-origin-note";
import type { SessionContext, V2Context, V2Message } from "../hooks/types";
import {
    RAW_MESSAGE_TYPES,
    type StoreRow,
    type V2RowStamp,
    type V2StoreReader,
} from "../store-reader";
import { supersededInstructionIDs } from "./code-mode-catalog";
import { cutOffRenderer } from "./cut-off-rows";
import { rememberHostMedia } from "./host-media";
import {
    type InstructionsLeftOut,
    instructionsLeftOut,
    mergeInstructionsLeftOut,
    raisesInstructionsLeftOut,
    recordInstructionsLeftOut,
    retiredByStoredSequence,
    retiredLiveInstructionIDs,
} from "./instruction-supersession";
import type { NativeFoldCache, NativeRowRecord } from "./memory-cache";
import { encodeNative, NativeReplayUnavailable, reviveNative } from "./native-codec";
import {
    type AdmissionV3,
    type CapturedReplayV3,
    ControlMetadataUnavailable,
    captureControls,
    controlsThrough,
    effortPart,
    encodeAdmissionV3,
    floorFor,
    hostCheckpointCarrier,
    importedFloor,
    insertControls,
    instructionRetirement,
    type ReplayFloor,
    type ReplayStateV3,
    validAdmissionV3,
    validCapturedReplayV3,
    validFloor,
    validReplayState,
} from "./native-replay-v3";
import { foldDigest, stripCheckpointRecentContext } from "./owner";
import { restoreAfter } from "./partial-boundary";
import { readerRestoreMedia, restoreRow, unavailableAttachmentLog } from "./restore";
import { isCheckpointNote } from "./summary";

interface NativeTail {
    model: string;
    sourceSeq: number;
    baseline?: string;
    replay?: ReplayStateV3;
}
interface Snapshot {
    source: string;
    sessionID: string;
    admissionID: string;
    summary: string;
}
interface DurableSnapshot {
    sourceDigest: string;
    sessionID: string;
    admissionID: string;
    summaryDigest: string;
    historyDigest: string;
}
interface SupplyArgs {
    draft: SessionContext;
    reader: V2StoreReader;
    /** Magic Context's history head this checkpoint stands for. */
    summary: string;
    /** The text the host stores for the checkpoint; the head itself when absent.
     * Admission proofs bind this stored text, because later passes compare them
     * with the host's checkpoint row. */
    checkpointText?: string;
    previousCut?: StoreRow<"compaction">;
    manual?: { replay: ReplayStateV3; commit: () => void };
    expectedRunningID?: string;
    onRefusal?: (reason: string) => void;
}
const coordinates = new WeakMap<V2Message, string>();
const sequences = new WeakMap<V2Message, number>();
export function nativeRowSequence(message: V2Message): number | undefined {
    return sequences.get(message);
}
export function nativeRowID(message: V2Message): string | undefined {
    // An effort change comes from a model-switch event, not a replayable conversation row.
    if (effortPart(message)) return undefined;
    return coordinates.get(message) ?? message.id;
}
export function bindNativeRowID(message: V2Message, id: string, seq?: number): void {
    coordinates.set(message, id);
    if (seq !== undefined) sequences.set(message, seq);
}

function controlRowID(message: V2Message): string | undefined {
    // An effort change after a user row goes after the prompt, not after its origin note.
    return message.role === "user" && !message.id ? undefined : nativeRowID(message);
}
/**
 * Copies of a pass's input for the row cache, each with the stored row it came
 * from. A row restored from behind the history summary carries only its source
 * mark; without the coordinate it would be found again by its text and cached
 * as part of a newer row with the same text.
 */
export function copyNativeInput(messages: readonly V2Message[]): V2Message[] {
    const copies = reviveNative(encodeNative(messages));
    copies.forEach((copy, i) => {
        const original = messages[i];
        const source = original && (instructionRowSource(original) as StoreRow | undefined);
        const id = (original && nativeRowID(original)) ?? source?.id;
        if (id !== undefined) coordinates.set(copy, id);
        const seq = original && sequences.get(original);
        if (seq !== undefined) sequences.set(copy, seq);
    });
    return copies;
}
export function isLocalCheckpoint(row: StoreRow): row is StoreRow<"compaction"> {
    return (
        row.type === "compaction" &&
        row.data.status === "completed" &&
        row.data.providerContext === undefined &&
        (row.data.native as { messages?: unknown } | undefined)?.messages === undefined
    );
}
export function isAdmittedLocalCheckpoint(
    storage: NativeFoldCache,
    sessionID: string,
    cut: StoreRow<"compaction">,
): boolean {
    if (!isLocalCheckpoint(cut) || cut.session_id !== sessionID) return false;
    const admission = storage.admission(sessionID, cut.id);
    if (!admission?.payload || admission.digest !== foldDigest(admission.payload)) return false;
    try {
        const snapshot = JSON.parse(admission.payload) as Snapshot;
        return (
            snapshot.source === storage.sourceID &&
            snapshot.sessionID === sessionID &&
            snapshot.admissionID === cut.id &&
            snapshot.summary === cut.data.summary
        );
    } catch {
        return false;
    }
}
const conversational = (row: { type: string }) =>
    (RAW_MESSAGE_TYPES as readonly string[]).includes(row.type) || row.type === "location-switched";
const historyDigest = (reader: V2StoreReader, sessionID: string, through: number, after = -1) =>
    foldDigest(JSON.stringify(reader.range(sessionID, after, through).filter(conversational)));
const admissionKey = (sessionID: string) => `native-fold/v2/${encodeURIComponent(sessionID)}`;
const capturedReplayKey = (sessionID: string) =>
    `native-fold-state/v3/${encodeURIComponent(sessionID)}`;

export async function forgetNativeFoldProvenance(
    storage: V2Context["storage"],
    sessionID: string,
    legacyOnly = false,
): Promise<void> {
    const remove = async (key: string) => {
        if (storage.remove) await storage.remove(key);
        else await storage.set(key, null);
    };
    if (!legacyOnly) {
        await remove(admissionKey(sessionID));
        await remove(`native-fold/v3/${encodeURIComponent(sessionID)}`);
        await remove(capturedReplayKey(sessionID));
    }
    if (!storage.scan) return;
    let after: string | undefined;
    do {
        const page = await storage.scan({ prefix: "native-fold/v1/", after, limit: 100 });
        for (const { key } of page.entries) {
            // Legacy keys put the source hash before the session id. Scan
            // those keys even if this process has not observed the source.
            if (key.slice("native-fold/v1/".length).split("/").slice(1).join("/") === sessionID)
                await remove(key);
        }
        after = page.next;
    } while (after);
}

interface FloorCoverage {
    id: string | null;
    after: number;
}

interface LegacyPassInstructions {
    leftOut?: InstructionsLeftOut;
    restoreCoveredThrough?: number;
    stageRetirement?: () => void;
}

/**
 * The instruction rows `record` leaves out of the request when it is a record
 * without the covered-row coordinate, as 0.49.95 and 0.49.96 wrote every
 * record. Served natively, such a record hides every system row through its
 * floor and the rows it retires; through the managed-history fallback, only
 * the rows it retires. Undefined for a record with the coordinate, and for a
 * floor before the first row, which hides nothing.
 */
function legacyLeftOut(
    record: AdmissionV3,
): Record<"native" | "fallback", InstructionsLeftOut> | undefined {
    const replay = record.replay;
    if (replay.reclaimCoveredInstructionsThrough !== undefined || replay.floor.after < 0)
        return undefined;
    const through = replay.retiredInstructionThrough ?? -1;
    const ids = [...(replay.retiredInstructionIDs ?? [])];
    return {
        native: { through: Math.max(replay.floor.after, through), ids },
        fallback: { through, ids },
    };
}

/** A disposable per-session row cache. The host owns the session history and
 * every edit and revert to it; this cache only holds copies. Host events
 * invalidate the copies of hidden rows, and visible rows are replaced from each
 * incoming draft. Rows missing from the cache or invalidated are rebuilt once
 * from the host store with restoreRow.
 */
export class NativeFoldReplay {
    private readonly changed = new Set<string>();
    private readonly dirty = new Set<string>();
    private readonly unavailable = new Set<string>();
    private readonly metadata = new Map<string, V2RowStamp[]>();
    private readonly metadataThrough = new Map<string, number>();
    private readonly metadataAfter = new Map<string, number | undefined>();
    // Keep one identity-only most-recently-used entry outside the optional
    // transcript budget. Large transcripts may be evicted after every request;
    // their unchanged source stamps must not be queried again on every warm capture.
    // Source identity, range and edit invalidation still fence reuse, and switching
    // sessions replaces this entry rather than retaining unbounded per-session metadata.
    private stampMRU?: {
        sessionID: string;
        source: string;
        through: number;
        after: number | undefined;
        rows: V2RowStamp[];
    };
    private readonly loaded = new Map<string, number>();
    private readonly sources = new Map<string, string>();
    // The host database file the session's in-memory capture state (tail,
    // retained replay, rows, row stamps) was read from. A backup restored over
    // the host's path while the session is warm must not let that state stand
    // in for the new file, so every reader compares against it first. Memory
    // only: eviction and forget clear it with the state it describes.
    private readonly memorySources = new Map<string, string>();
    private readonly staleHeads = new Set<string>();
    private readonly unprovenControls = new Set<string>();
    private readonly reportedCaptureReplacements = new Set<string>();
    private readonly reportedForeignRefreshes = new Set<string>();
    private readonly editedAdmissions = new Map<
        string,
        {
            original: AdmissionV3;
            replay: ReplayStateV3;
        }
    >();
    private readonly legacyUpgrades = new Map<
        string,
        {
            value: AdmissionV3;
            rows: StoreRow[];
            started: number;
        }
    >();
    // The checkpoint record admits() or replayAdmission() read for a pass,
    // with that pass's reader; see passRecord.
    private readonly passRecords = new Map<
        string,
        { reader: V2StoreReader; record: AdmissionV3 | undefined }
    >();
    // What a pass leaves out because of a record without the covered-row
    // coordinate, recorded only once the pass is sent (commitPassLeftOut).
    private readonly passLeftOut = new Map<string, InstructionsLeftOut>();
    constructor(
        readonly storage: NativeFoldCache,
        private readonly openReader: (sessionID: string) => V2StoreReader,
        private readonly admissions?: V2Context["storage"],
        private readonly options: {
            protocol?: 2 | 3;
            log?: (sessionID: string, line: string) => void;
            rendersHistory?: (sessionID: string) => boolean;
            deferCoveredInstructionRetirement?: () => boolean;
            servesHostCheckpoint?: (sessionID: string, checkpointID: string) => boolean;
            onUncoveredFloor?: (
                sessionID: string,
                floor: ReplayFloor,
                coverage: FloorCoverage,
            ) => void;
        } = {},
    ) {
        storage.onEvict((sessionID) => this.clear(sessionID));
    }
    private account(sessionID: string): void {
        const source = this.sources.get(sessionID);
        let bytes = 256 + (source?.length ?? 0) * 2;
        for (const row of this.metadata.get(sessionID) ?? [])
            bytes += 128 + (row.id.length + row.type.length) * 2;
        this.storage.accountReplay(sessionID, bytes);
    }

    async observeSource(sessionID: string, reader: V2StoreReader): Promise<string> {
        const source = reader.hostIdentity();
        const prior = this.sources.get(sessionID);
        if (prior && prior !== source) await this.forget(sessionID);
        this.sources.set(sessionID, source);
        this.account(sessionID);
        return source;
    }
    onEvent(event: { type?: string; data?: { sessionID?: string; to?: string } }): void {
        const sessionID = event.data?.sessionID;
        if (
            sessionID &&
            (event.type?.startsWith("session.revert.") ||
                event.type === "session.message.content.updated")
        )
            this.invalidate(sessionID);
    }
    invalidate(sessionID: string, suppressNomination = false): void {
        if (this.stampMRU?.sessionID === sessionID) this.stampMRU = undefined;
        if (suppressNomination) this.unavailable.add(sessionID);
        this.dirty.add(sessionID);
        this.changed.add(sessionID);
        this.metadata.delete(sessionID);
        this.metadataThrough.delete(sessionID);
        this.account(sessionID);
    }
    private tail(sessionID: string): NativeTail | undefined {
        const record = this.storage.tail(sessionID);
        return record ? (JSON.parse(record.data) as NativeTail) : undefined;
    }
    async baseline(sessionID: string): Promise<string | undefined> {
        return this.tail(sessionID)?.baseline;
    }
    async retiredInstructionThrough(sessionID: string, reader: V2StoreReader): Promise<number> {
        if (!reader.latestCompaction(sessionID)) return -1;
        return (await this.floorState(sessionID, reader))?.retiredInstructionThrough ?? -1;
    }
    async instructionRetirement(sessionID: string, reader: V2StoreReader) {
        if (!reader.latestCompaction(sessionID)) return instructionRetirement();
        return instructionRetirement(await this.floorState(sessionID, reader));
    }

    async coveredInstructionReclaimBoundary(
        sessionID: string,
        cut: StoreRow<"compaction">,
        reader: V2StoreReader,
    ): Promise<number | undefined> {
        if (!this.options.deferCoveredInstructionRetirement?.()) return undefined;
        const admission = await this.passRecord(sessionID, reader);
        if (
            admission?.proof.admissionID !== cut.id ||
            admission.proof.sourceDigest !== foldDigest(reader.hostIdentity()) ||
            admission.proof.summaryDigest !== foldDigest(cut.data.summary ?? "") ||
            admission.replay.reclaimCoveredInstructionsThrough === undefined
        )
            return undefined;
        const coverage = this.historyCoverage(sessionID, reader);
        return coverage &&
            this.floorCovered(sessionID, admission.replay.floor, coverage, admission.replay)
            ? admission.replay.reclaimCoveredInstructionsThrough
            : undefined;
    }

    /** The instruction rows the record admitted for this pass retires. */
    async admittedInstructionRetirement(sessionID: string, reader: V2StoreReader) {
        return instructionRetirement((await this.passRecord(sessionID, reader))?.replay);
    }

    /**
     * The instruction rows this pass's request must leave out because a
     * checkpoint record without the covered-row coordinate left them out,
     * for the path that served the pass (`native`: the record was admitted
     * and replayed; `fallback`: the request was rebuilt from managed history).
     *
     * A native admission can hide more rows than the last sent request did.
     * Restore those rows when the saved request shows it carried them. The
     * usual instruction reclaim can then retire them if this pass may rewrite
     * the prefix. Without evidence, use the path the old release would take.
     * What this pass adds is recorded by commitPassLeftOut once it is sent.
     */
    async leftOutForPass(
        sessionID: string,
        cut: StoreRow<"compaction">,
        reader: V2StoreReader,
        served: "native" | "fallback",
    ): Promise<LegacyPassInstructions> {
        const stored = instructionsLeftOut(this.storage.db, sessionID);
        const record = await this.passRecord(sessionID, reader);
        if (
            !record ||
            record.proof.sourceDigest !== foldDigest(reader.hostIdentity()) ||
            (stored && served === "fallback")
        )
            return { leftOut: stored };
        const legacy = legacyLeftOut(record);
        if (!legacy || !raisesInstructionsLeftOut(stored, legacy.native))
            return { leftOut: stored };

        const path = this.legacyPath(sessionID, record, cut, reader, served);
        const value = mergeInstructionsLeftOut(stored, legacy[path]);
        if (raisesInstructionsLeftOut(stored, legacy[path])) this.passLeftOut.set(sessionID, value);
        if (served !== "native" || path !== "fallback") return { leftOut: value };

        return {
            leftOut: value,
            restoreCoveredThrough: record.replay.floor.after,
            stageRetirement: () =>
                this.passLeftOut.set(sessionID, mergeInstructionsLeftOut(value, legacy.native)),
        };
    }

    /**
     * The path the old release's next request would have taken over `record`
     * in the state this code sees, if the saved request cannot tell us what
     * was sent. The old release served a record natively only while it named the
     * latest completed checkpoint and its proof held (the same checks admits()
     * makes); otherwise it rebuilt the request from managed history, which
     * sends the summary-covered rows. A saved request takes precedence in
     * either direction: the admission could have failed or recovered since
     * that request was sent.
     */
    private legacyPath(
        sessionID: string,
        record: AdmissionV3,
        cut: StoreRow<"compaction"> | undefined,
        reader: V2StoreReader,
        served?: "native" | "fallback",
    ): "native" | "fallback" {
        const carried = this.savedRequestCarriedCovered(sessionID, record, reader);
        if (carried !== undefined) return carried ? "fallback" : "native";
        if (
            served === "native" ||
            (served === undefined && cut && this.oldReleaseAdmits(sessionID, record, cut, reader))
        )
            return "native";
        return "fallback";
    }

    /** Whether the old release would have replayed `record` natively for `cut`. */
    private oldReleaseAdmits(
        sessionID: string,
        record: AdmissionV3,
        cut: StoreRow<"compaction">,
        reader: V2StoreReader,
    ): boolean {
        return (
            isLocalCheckpoint(cut) &&
            record.proof.admissionID === cut.id &&
            record.proof.sourceDigest === foldDigest(reader.hostIdentity()) &&
            record.proof.summaryDigest === foldDigest(cut.data.summary ?? "") &&
            validFloor(reader, sessionID, record.replay.floor) &&
            this.floorCovered(
                sessionID,
                record.replay.floor,
                this.historyCoverage(sessionID, reader),
                record.replay,
            ) &&
            record.proof.historyDigest ===
                historyDigest(reader, sessionID, cut.seq - 1, record.replay.floor.after)
        );
    }

    /**
     * Whether the last request saved for the session carried system rows at
     * or before the floor of `record`: true or false when it can tell,
     * undefined when it cannot. A saved request names system rows only by
     * position, so it counts them: before its first conversation row, a
     * request served natively holds exactly the system rows between the floor
     * and that row that the record does not retire; one rebuilt from managed
     * history also holds the covered rows in front of them. A saved request
     * whose first conversation row is not after the floor predates the record.
     */
    private savedRequestCarriedCovered(
        sessionID: string,
        record: AdmissionV3,
        reader: V2StoreReader,
    ): boolean | undefined {
        let slot: ReturnType<typeof getSlot>;
        try {
            slot = getSlot(sessionID) ?? loadPersistedLkgSlot(this.storage.db, sessionID);
        } catch {
            return undefined;
        }
        if (!slot) return undefined;
        let firstID: string | undefined;
        let instructionCount = 0;
        for (const id of slot.inputIdSeq) {
            if (!id.startsWith("\0")) {
                firstID = id;
                break;
            }
            if (id.startsWith("\0mc-system:")) instructionCount++;
            else if (!id.startsWith(HOST_ORIGIN_NOTE_REPLAY_PREFIX)) return undefined;
        }
        const seq = firstID === undefined ? undefined : reader.sequenceForId(sessionID, firstID);
        const floor = record.replay.floor.after;
        if (seq === undefined || seq <= floor) return undefined;
        const retired = instructionRetirement(record.replay);
        const between = reader
            .instructionRowsThrough(sessionID, seq - 1)
            .filter((row) => row.seq > floor && !retired(row)).length;
        if (instructionCount === between) return false;
        return instructionCount > between ? true : undefined;
    }

    /** Records what this sent pass left out because of an old checkpoint record. */
    commitPassLeftOut(sessionID: string): boolean {
        const value = this.passLeftOut.get(sessionID);
        this.passLeftOut.delete(sessionID);
        return !value || recordInstructionsLeftOut(this.storage.db, sessionID, value);
    }

    cancelPassLeftOut(sessionID: string): void {
        this.passLeftOut.delete(sessionID);
        this.passRecords.delete(sessionID);
    }

    /**
     * The record admits() or replayAdmission() read with this pass's reader.
     * The readers above use it so that working out the covered rows costs no
     * host storage read of its own; a record this instance writes afterwards
     * drops it. Another pass (another reader) reads the record again.
     */
    private async passRecord(
        sessionID: string,
        reader: V2StoreReader,
    ): Promise<AdmissionV3 | undefined> {
        const seen = this.passRecords.get(sessionID);
        if (seen?.reader === reader) return seen.record;
        const record = await this.readV3(sessionID);
        this.passRecords.set(sessionID, { reader, record });
        return record;
    }

    /**
     * Before a record of this release replaces `previous`, a record without
     * the covered-row coordinate, remember what `previous` leaves out of the
     * request, unless a sent request already recorded it: what a pass in
     * progress worked out, or else what the old release's next request would
     * have left out (see `legacyPath`). False when it cannot be remembered;
     * the caller then keeps `previous`, whose rows the next pass can still
     * work out from it.
     */
    private rememberLegacyLeftOut(
        sessionID: string,
        previous: AdmissionV3 | undefined,
        reader: V2StoreReader,
    ): boolean {
        if (!previous || previous.proof.sourceDigest !== foldDigest(reader.hostIdentity()))
            return true;
        if (instructionsLeftOut(this.storage.db, sessionID)) return true;
        const leftOut =
            this.passLeftOut.get(sessionID) ??
            legacyLeftOut(previous)?.[
                this.legacyPath(sessionID, previous, reader.latestCompaction(sessionID), reader)
            ];
        if (!leftOut) return true;
        try {
            return recordInstructionsLeftOut(this.storage.db, sessionID, leftOut);
        } catch {
            return false;
        }
    }

    /** A deliberate host compaction rebuilds history but must keep unsummarized conversation. */
    async prepareManualFold(
        sessionID: string,
        reader: V2StoreReader,
        boundaryID: string | null,
        summary: string,
        /**
         * Whether the fold serves another history head, which makes the next
         * request a rebuild. Only then may it leave out a row the last request
         * carried; otherwise the next pass that may rebuild retires those rows.
         */
        headChanged = true,
    ): Promise<ReplayStateV3> {
        const running = reader.latestRunningCompaction(sessionID);
        if (!running || this.options.protocol !== 3)
            throw new NativeReplayUnavailable("Manual compaction has no running host checkpoint");
        const previous = await this.floorState(sessionID, reader);
        if (this.unprovenControls.has(sessionID) || previous?.blocked)
            throw new NativeReplayUnavailable("Manual compaction controls have not been captured");
        const seq = boundaryID ? reader.sequenceForId(sessionID, boundaryID) : undefined;
        const row = seq === undefined ? undefined : reader.range(sessionID, seq - 1, seq)[0];
        const first = reader.page(sessionID, { limit: 1 }).rows[0];
        // A newly rendered summary can cover less than the previous baseline.
        // Its boundary, not the previous checkpoint's higher floor, owns this cut.
        let floor = row ? floorFor(row, "summary") : undefined;
        floor ??= first ? floorFor(first, "start") : undefined;
        if (!floor) throw new NativeReplayUnavailable("Manual compaction has no history boundary");
        const instructions = reader.instructionRowsThrough(sessionID, running.seq - 1);
        const retiredInstructionIDs: string[] = [];
        const superseded = supersededInstructionIDs(instructions);
        const liveRetired = retiredLiveInstructionIDs(this.storage.db, sessionID);
        const alreadyLeftOut = instructionRetirement(previous);
        const keptOut = retiredByStoredSequence(this.storage.db, sessionID);
        for (const instruction of [...instructions].reverse()) {
            const text = instruction.data.text ?? "";
            // A row that only the previous record left out stays listed even once
            // the summary covers it: covered rows are served unless something
            // retires them. Beyond summary coverage, also retire a same-identity
            // replacement (the host's catalog notice) or content re-stated by
            // the fresh fold.
            if (
                (alreadyLeftOut(instruction) && !keptOut(instruction)) ||
                (instruction.seq > floor.after &&
                    (liveRetired.has(instruction.id) ||
                        (headChanged &&
                            (superseded.has(instruction.id) ||
                                (text.length > 0 && summary.includes(text))))))
            )
                retiredInstructionIDs.push(instruction.id);
        }
        const retiredThrough = this.options.deferCoveredInstructionRetirement?.()
            ? previous?.retiredInstructionThrough
            : floor.after;
        return {
            floor,
            controls: previous?.controls ?? [],
            ...(retiredThrough !== undefined && retiredThrough >= 0
                ? { retiredInstructionThrough: retiredThrough }
                : {}),
            retiredInstructionIDs,
        };
    }
    private admissionKey(sessionID: string): string {
        return this.options.protocol === 3
            ? `native-fold/v3/${encodeURIComponent(sessionID)}`
            : admissionKey(sessionID);
    }
    private report(sessionID: string, reason: string): void {
        try {
            this.options.log?.(sessionID, `v3 host fold: ${reason}`);
        } catch {}
    }
    private reportOnce(sessionID: string, reported: Set<string>, message: string): void {
        if (reported.has(sessionID)) return;
        reported.add(sessionID);
        const sessionLog = this.options.log;
        try {
            sessionLog?.(sessionID, message);
        } catch {}
    }
    private reportCaptureReplacement(sessionID: string): void {
        this.reportOnce(
            sessionID,
            this.reportedCaptureReplacements,
            "v3 host fold: capture skipped: host database file changed between readers",
        );
    }
    private historyCoverage(sessionID: string, reader: V2StoreReader): FloorCoverage | undefined {
        if (!this.options.rendersHistory?.(sessionID)) return undefined;
        const db = this.storage.db;
        const cached = db
            .prepare(
                "SELECT cached_m0_last_baseline_end_message_id AS id, cached_m0_bytes IS NOT NULL AS hasBytes FROM session_meta WHERE session_id=?",
            )
            .get(sessionID) as { id: string | null; hasBytes: number } | null;
        const id = cached?.hasBytes ? cached.id : getLastCompartmentEndMessageId(db, sessionID);
        const after = id
            ? reader.sequenceForId(sessionID, id)
            : (reader.earliestSequence(sessionID) ?? 0) - 1;
        // A missing boundary needs store-based repair or replay refusal. It
        // does not prove that the cached summaries cover no rows.
        return after === undefined ? undefined : { id, after };
    }
    private floorCovered(
        sessionID: string,
        floor: ReplayFloor,
        coverage?: FloorCoverage,
        record?: ReplayStateV3,
    ): boolean {
        // Legacy admissions proved coverage with the serialized transcript.
        // After its retirement, the rendered summary boundary is the evidence.
        if (
            !coverage ||
            floor.kind === "start" ||
            (floor.kind === "host-checkpoint" &&
                !record?.withoutRecentContext &&
                this.options.servesHostCheckpoint?.(sessionID, floor.id)) ||
            floor.after <= coverage.after
        )
            return true;
        this.options.onUncoveredFloor?.(sessionID, floor, coverage);
        return false;
    }
    private async floorState(
        sessionID: string,
        reader: V2StoreReader,
        boundary?: { id: string; summary: string },
        served?: SessionContext,
        preferCapture = false,
    ): Promise<ReplayStateV3 | undefined> {
        const source = reader.hostIdentity();
        // Every caller passes the reader it will act on; memory read from
        // another file is dropped before it can supply a floor or controls.
        await this.fenceMemory(sessionID, source);
        const coverage = this.historyCoverage(sessionID, reader);
        const retained = this.tail(sessionID)?.replay;
        const controlsKnown = (replay: ReplayStateV3) =>
            replay.controls.every(
                (control) =>
                    !control.after || reader.sequenceForId(sessionID, control.after) !== undefined,
            );
        const memory =
            retained &&
            validReplayState(retained) &&
            controlsKnown(retained) &&
            validFloor(reader, sessionID, retained.floor) &&
            this.floorCovered(sessionID, retained.floor, coverage, retained)
                ? retained
                : undefined;
        const cut = reader.latestCompaction(sessionID);
        const saved = await this.readV3(sessionID);
        const durable =
            saved &&
            saved.proof.sourceDigest === foldDigest(source) &&
            (!cut || saved.proof.admissionID === cut.id) &&
            controlsKnown(saved.replay) &&
            validFloor(reader, sessionID, saved.replay.floor) &&
            this.floorCovered(sessionID, saved.replay.floor, coverage, saved.replay)
                ? saved.replay
                : undefined;
        const marker = importedFloor(reader, sessionID, cut?.seq);
        const imported =
            marker && this.floorCovered(sessionID, marker, coverage) ? marker : undefined;
        const capturedRecord = await this.readCapturedReplay(sessionID, reader);
        const captured =
            capturedRecord &&
            this.floorCovered(sessionID, capturedRecord.floor, coverage, capturedRecord)
                ? capturedRecord
                : undefined;
        const existing = preferCapture
            ? (captured ?? memory ?? durable)
            : (memory ?? durable ?? captured);
        // A store coordinate cannot prove that a previously served effort
        // marker was absent. Only a fresh capture may establish empty controls.
        if (preferCapture && !existing && !served) return undefined;
        let floor: ReplayFloor | undefined = existing?.floor ?? imported;
        if (imported && (!floor || imported.after > floor.after)) floor = imported;
        if (cut) {
            const meta = readSessionMeta(this.storage.db, sessionID);
            const max = this.storage.db
                .prepare("SELECT COALESCE(MAX(id),0) AS id FROM m0_mutation_log WHERE session_id=?")
                .get(sessionID) as { id: number };
            const bound = this.storage.db
                .prepare(
                    "SELECT cached_m0_last_baseline_end_message_id AS id FROM session_meta WHERE session_id=?",
                )
                .get(sessionID) as { id: string | null } | undefined;
            const seq = bound?.id ? reader.sequenceForId(sessionID, bound.id) : undefined;
            if (
                meta.cachedM0Bytes &&
                max.id <= (meta.cachedM0MaxMutationId ?? 0) &&
                seq !== undefined &&
                (!floor || seq > floor.after)
            ) {
                const row = reader
                    .range(sessionID, seq - 1, seq)
                    .find((row) => row.id === bound?.id);
                if (row) floor = floorFor(row, "summary");
            }
        }
        const baseline = served ? this.servedBaseline(served) : undefined;
        if (boundary && baseline === boundary.summary) {
            const seq = reader.sequenceForId(sessionID, boundary.id);
            if (seq !== undefined && (!floor || seq > floor.after)) {
                const row = reader
                    .range(sessionID, seq - 1, seq)
                    .find((row) => row.id === boundary.id);
                if (row) floor = floorFor(row, "summary");
            }
        }
        if (!floor && !cut) {
            const row = reader.page(sessionID, { limit: 1 }).rows[0];
            if (row) floor = floorFor(row, "start");
        }
        return floor
            ? { ...existing, floor, controls: existing?.controls ?? [], blocked: existing?.blocked }
            : undefined;
    }
    private async readV3(sessionID: string): Promise<AdmissionV3 | undefined> {
        const saved = (await this.admissions?.get(this.admissionKey(sessionID))) as
            | { payload?: string; digest?: string }
            | undefined;
        if (typeof saved?.payload !== "string" || saved.digest !== foldDigest(saved.payload))
            return undefined;
        try {
            const value: unknown = JSON.parse(saved.payload);
            return validAdmissionV3(value) && value.proof.sessionID === sessionID
                ? value
                : undefined;
        } catch {
            return undefined;
        }
    }

    private async readCapturedReplay(
        sessionID: string,
        reader: V2StoreReader,
    ): Promise<ReplayStateV3 | undefined> {
        const saved = (await this.admissions?.get(capturedReplayKey(sessionID))) as
            | { payload?: string; digest?: string }
            | undefined;
        if (typeof saved?.payload !== "string" || saved.digest !== foldDigest(saved.payload))
            return undefined;
        try {
            const value: unknown = JSON.parse(saved.payload);
            return validCapturedReplayV3(value) &&
                value.sessionID === sessionID &&
                value.sourceDigest === foldDigest(reader.hostIdentity()) &&
                value.through <= reader.latestSequence(sessionID) &&
                validFloor(reader, sessionID, value.replay.floor) &&
                value.replay.controls.every(
                    (control) =>
                        !control.after ||
                        reader.sequenceForId(sessionID, control.after) !== undefined,
                )
                ? value.replay
                : undefined;
        } catch {
            return undefined;
        }
    }

    private async saveCapturedReplay(
        sessionID: string,
        replay: ReplayStateV3,
        reader: V2StoreReader,
        sourceDigest: string,
    ): Promise<void> {
        const value: CapturedReplayV3 = {
            version: 3,
            sessionID,
            sourceDigest,
            through: reader.latestSequence(sessionID),
            replay,
        };
        if (!validCapturedReplayV3(value))
            throw new Error("Unsupported captured native replay metadata");
        const payload = JSON.stringify(value);
        try {
            await this.admissions?.set(capturedReplayKey(sessionID), {
                payload,
                digest: foldDigest(payload),
            });
            this.unprovenControls.delete(sessionID);
        } catch (error) {
            this.unprovenControls.add(sessionID);
            throw error;
        }
    }
    private servedBaseline(draft: SessionContext): string | undefined {
        const identified = draft.messages
            .find((message) => message.id === HEAD_IDS[0])
            ?.content.find((part) => part.type === "text")?.text;
        if (typeof identified === "string") return identified;
        if (this.options.protocol !== 3) return undefined;
        const cached = readSessionMeta(this.storage.db, draft.sessionID).cachedM0Bytes?.toString(
            "utf8",
        );
        const checkpointID =
            this.tail(draft.sessionID)?.replay?.floor.kind === "host-checkpoint"
                ? this.tail(draft.sessionID)?.replay?.floor.id
                : undefined;
        return cached &&
            draft.messages.some((message) =>
                message.content.some(
                    (part) =>
                        part.type === "text" &&
                        (part.text === cached ||
                            (message.id === checkpointID &&
                                typeof part.text === "string" &&
                                part.text.includes(`<summary>\n${cached}\n</summary>`))),
                ),
            )
            ? cached
            : undefined;
    }
    private async retainReplay(
        sessionID: string,
        replay: ReplayStateV3,
        model: string,
        sourceSeq: number,
        source: string,
    ): Promise<void> {
        await this.fenceMemory(sessionID, source);
        const tail = this.tail(sessionID) ?? { model, sourceSeq };
        await this.storage.saveTail(sessionID, JSON.stringify({ ...tail, replay }), []);
        if (!this.storage.tail(sessionID))
            await this.storage.saveTail(
                sessionID,
                JSON.stringify({ model, sourceSeq, replay }),
                [],
            );
        // Record last: a save that pushes the session over its byte budget
        // evicts it, and eviction forgets the recorded file with the state.
        this.memorySources.set(sessionID, source);
    }
    /** Drop the session's in-memory capture state when it came from a different
     * host database file than `source`, or when the file it came from is not
     * known (an eviction between a write and its record). Both are lookups in
     * memory with no I/O, so a file that is never exchanged pays nothing. */
    private async fenceMemory(sessionID: string, source: string): Promise<void> {
        const recorded = this.memorySources.get(sessionID);
        if (recorded === source) return;
        if (
            recorded === undefined &&
            !this.storage.holdsState(sessionID) &&
            !this.metadata.has(sessionID)
        )
            return;
        await this.discardCapture(sessionID);
        this.reportCaptureReplacement(sessionID);
    }
    private async discardCapture(sessionID: string): Promise<void> {
        if (this.stampMRU?.sessionID === sessionID) this.stampMRU = undefined;
        const source = this.sources.get(sessionID);
        const forgotten = this.storage.forget(sessionID);
        // Keep the prior observation so the next managed pass can still detect
        // the replacement and invalidate any older durable state as usual.
        if (source !== undefined) {
            this.sources.set(sessionID, source);
            this.account(sessionID);
        }
        await forgotten;
    }
    async canBootstrapLegacy(sessionID: string): Promise<boolean> {
        if (this.options.protocol !== 3 || !this.admissions) return false;
        // Even an unreadable or stale receipt may stand for a native checkpoint.
        // Do not bootstrap while any native capture or admission is present.
        const receipts = await Promise.all(
            [
                admissionKey(sessionID),
                this.admissionKey(sessionID),
                capturedReplayKey(sessionID),
            ].map((key) => this.admissions?.get(key)),
        );
        return (
            receipts.every((receipt) => receipt == null) &&
            !this.tail(sessionID)?.replay &&
            !this.unprovenControls.has(sessionID)
        );
    }
    async canFold(sessionID: string, reader: V2StoreReader): Promise<boolean>;
    async canFold(
        sessionID: string,
        reader: V2StoreReader,
        recoverLegacy: (() => Promise<boolean>) | undefined,
    ): Promise<boolean | "recover-legacy">;
    async canFold(
        sessionID: string,
        reader: V2StoreReader,
        recoverLegacy?: () => Promise<boolean>,
    ): Promise<boolean | "recover-legacy"> {
        if (this.options.protocol !== 3) {
            const future = await this.admissions?.get(
                `native-fold/v3/${encodeURIComponent(sessionID)}`,
            );
            if (future) {
                this.report(sessionID, "refused: unsupported admission version");
                return false;
            }
            return true;
        }
        if (
            (await this.admissions?.get(admissionKey(sessionID))) &&
            !(await this.readV3(sessionID))
        ) {
            this.report(sessionID, "fold refused: V2 upgrade has not completed a rebuilding pass");
            return false;
        }
        if (this.unprovenControls.has(sessionID)) {
            this.report(sessionID, "fold refused: capture controls have not been persisted");
            return false;
        }
        const replay = await this.floorState(sessionID, reader, undefined, undefined, true);
        if (!replay || replay.blocked) {
            if (!replay && recoverLegacy && (await recoverLegacy())) return "recover-legacy";
            this.report(
                sessionID,
                "refused: no usable host replay boundary; waiting for a permitted rebuild",
            );
            return false;
        }
        return true;
    }
    async restorationFloor(
        sessionID: string,
        _cut: StoreRow<"compaction">,
        reader: V2StoreReader,
        options?: { allowMissingFloor?: boolean },
    ): Promise<number | undefined> {
        // V2 records have no replay floor. A healthy writer stages a proven
        // summary boundary, a complete host checkpoint, or the legacy-only
        // validated source repair. It saves the new floor only after a successful
        // prefix rebuild. Read-only recovery cannot guess an origin or start
        // that repair while another writer owns the store.
        if (this.options.protocol !== 3) return undefined;
        const replay = await this.floorState(sessionID, reader);
        if (replay) return replay.floor.after;
        if (options?.allowMissingFloor) return undefined;
        const current = await this.admissions?.get(this.admissionKey(sessionID));
        const legacy = (await this.admissions?.get(admissionKey(sessionID))) as
            | { payload?: string }
            | undefined;
        if (current || legacy?.payload) {
            this.report(sessionID, "replay refused: no usable host checkpoint boundary");
            throw new NativeReplayUnavailable("Host checkpoint replay boundary is unavailable");
        }
        return undefined;
    }

    async prepareLegacyUpgrade(args: {
        draft: SessionContext;
        cut: StoreRow<"compaction">;
        reader: V2StoreReader;
        onHard?(): void;
    }): Promise<boolean> {
        const { draft, cut, reader } = args;
        const admissions = this.admissions;
        if (this.options.protocol !== 3 || !admissions || !isLocalCheckpoint(cut)) return false;
        if (await this.readV3(draft.sessionID)) return false;
        this.legacyUpgrades.delete(draft.sessionID);
        const started = performance.now();
        const receipt = (await this.admissions?.get(admissionKey(draft.sessionID))) as
            | { payload?: string; digest?: string }
            | undefined;
        if (!receipt?.payload || receipt.digest !== foldDigest(receipt.payload)) return false;
        let legacy: DurableSnapshot;
        try {
            legacy = JSON.parse(receipt.payload) as DurableSnapshot;
        } catch {
            return false;
        }
        if (
            legacy.sourceDigest !== foldDigest(reader.hostIdentity()) ||
            legacy.sessionID !== draft.sessionID ||
            legacy.admissionID !== cut.id ||
            legacy.summaryDigest !== foldDigest(cut.data.summary ?? "") ||
            !/^[a-f0-9]{64}$/.test(legacy.historyDigest)
        )
            return false;

        // Preserve V2's full provenance check before trusting a legacy receipt.
        // This one validation read is also the repair input if the old record
        // cannot prove which source rows its served summary covered.
        const rows = reader.range(draft.sessionID, -1, cut.seq - 1).filter(conversational);
        if (foldDigest(JSON.stringify(rows)) !== legacy.historyDigest) return false;
        // keepID only bounds the host's retained tail. It does not prove that
        // Magic Context summarized every row before it.
        let floor: ReplayFloor | undefined;
        if (!floor) {
            const candidate = await this.floorState(draft.sessionID, reader);
            const cached = readSessionMeta(
                this.storage.db,
                draft.sessionID,
            ).cachedM0Bytes?.toString("utf8");
            if (
                candidate &&
                (candidate.floor.kind === "checkpoint" ||
                    (candidate.floor.kind === "summary" && cached === cut.data.summary))
            )
                floor = candidate.floor;
        }
        const mode = floor ? "bounded" : "source-repair";
        // Serialized recent text has no source identities, roles, boundaries or
        // multiplicity proof. Always project the validated source rows instead.
        // Staging this projection grants no permission to replace a prefix
        // whose served cache lifetime has not expired.
        floor ??= rows[0] ? floorFor(rows[0], "start") : floorFor(cut, "checkpoint");
        let controls: ReturnType<typeof captureControls> = [];
        let blocked = false;
        try {
            controls = captureControls(
                draft,
                nativeRowID,
                new Set(draft.messages.flatMap((message) => nativeRowID(message) ?? [])),
            );
        } catch (error) {
            if (!(error instanceof ControlMetadataUnavailable)) throw error;
            // Keep serving the host's controls, but do not nominate a new fold
            // until a later capture can preserve all of them.
            blocked = true;
        }
        const replay: ReplayStateV3 = {
            floor,
            controls,
            ...(blocked ? { blocked } : {}),
            upgrade: { admissionID: cut.id, mode },
        };
        const value: AdmissionV3 = {
            version: 3,
            replay,
            proof: {
                sourceDigest: legacy.sourceDigest,
                sessionID: draft.sessionID,
                admissionID: cut.id,
                summaryDigest: legacy.summaryDigest,
                historyDigest: foldDigest(
                    JSON.stringify(rows.filter((row) => row.seq > floor.after)),
                ),
            },
        };
        // A failed attempt leaves no durable V3 floor. The next healthy writer
        // retries under the same rebuild permission rather than replaying a
        // partially repaired prefix.
        this.legacyUpgrades.set(draft.sessionID, { value, rows, started });
        await this.retainReplay(
            draft.sessionID,
            replay,
            `${draft.model.providerID}/${draft.model.id}`,
            cut.seq - 1,
            reader.hostIdentity(),
        );
        return true;
    }

    legacyUpgradeInput(sessionID: string, model: SessionContext["model"]): V2Message[] | undefined {
        const pending = this.legacyUpgrades.get(sessionID);
        if (!pending) return undefined;
        // These rows were read earlier; a reader is opened only if one of them holds a
        // blob-backed attachment whose payload must be read from the host's store.
        let reader: V2StoreReader | undefined;
        const open = () => {
            const opened = this.openReader(sessionID);
            // The rows came from the file the upgrade was staged on; a payload
            // from another file must not be joined to them. This fails the
            // upgrade input for this pass, as a failed blob read does.
            if (foldDigest(opened.hostIdentity()) !== pending.value.proof.sourceDigest) {
                opened.close();
                throw new NativeReplayUnavailable("Host database file changed during upgrade");
            }
            return opened;
        };
        const blobs = {
            mediaBlob: (hash: string, sessionID: string) =>
                (reader ??= open()).mediaBlob(hash, sessionID),
        };
        const cutOff = this.cutOff(sessionID);
        const originNotes = this.originNotes(sessionID);
        try {
            return pending.rows
                .filter((row) => row.seq > pending.value.replay.floor.after)
                .flatMap((row) => {
                    const messages = originNotes(
                        this.rendered(structuredClone(row), model, blobs, cutOff),
                    );
                    for (const message of messages) bindNativeRowID(message, row.id, row.seq);
                    return messages;
                });
        } finally {
            reader?.close();
        }
    }

    async commitLegacyUpgrade(
        sessionID: string,
        prefixMutationPermitted: boolean,
    ): Promise<boolean> {
        if (!prefixMutationPermitted) return false;
        const pending = this.legacyUpgrades.get(sessionID);
        const admissions = this.admissions;
        if (!pending || !admissions) return false;
        // There is no reader here: the pending proof names the file the upgrade
        // was staged from, so retained memory from any other file, or from a
        // file no longer known, is dropped.
        const recorded = this.memorySources.get(sessionID);
        if (
            recorded === undefined
                ? this.storage.holdsState(sessionID) || this.metadata.has(sessionID)
                : foldDigest(recorded) !== pending.value.proof.sourceDigest
        ) {
            await this.discardCapture(sessionID);
            this.reportCaptureReplacement(sessionID);
        }
        const replay = this.tail(sessionID)?.replay ?? pending.value.replay;
        if (replay.blocked) return false;
        const value: AdmissionV3 = {
            ...pending.value,
            replay,
            proof: {
                ...pending.value.proof,
                historyDigest: foldDigest(
                    JSON.stringify(pending.rows.filter((row) => row.seq > replay.floor.after)),
                ),
            },
        };
        const payload = encodeAdmissionV3(value);
        this.passRecords.delete(sessionID);
        await admissions.set(this.admissionKey(sessionID), {
            payload,
            digest: foldDigest(payload),
        });
        this.legacyUpgrades.delete(sessionID);
        this.report(
            sessionID,
            `V2 upgrade-state HARD mode=${replay.upgrade?.mode} rows_read=${pending.rows.length} duration_ms=${Math.round(performance.now() - pending.started)} floor=${replay.floor.id}:${replay.floor.after}`,
        );
        return true;
    }

    cancelLegacyUpgrade(sessionID: string): void {
        this.legacyUpgrades.delete(sessionID);
    }

    async checkpointForReplay(sessionID: string, reader: V2StoreReader) {
        if (this.options.protocol !== 3) return undefined;
        const replay = await this.floorState(sessionID, reader);
        if (replay?.floor.kind !== "host-checkpoint") return undefined;
        const row = reader
            .range(sessionID, replay.floor.seq - 1, replay.floor.seq)
            .find((row) => row.id === replay.floor.id && row.type === "compaction");
        if (!row || !isLocalCheckpoint(row)) return undefined;
        const rendered = hostCheckpointCarrier(row);
        if (replay.withoutRecentContext)
            stripCheckpointRecentContext(rendered, row.data.summary ?? "");
        return { row, rendered, submitted: row.data.summary ?? "" };
    }

    async checkpointCovered(
        sessionID: string,
        checkpointID: string,
        sourceIdentity: string,
    ): Promise<void> {
        const admissions = this.admissions;
        if (!admissions) return;
        // The tail read below must come from the same file as the pass's draft.
        await this.fenceMemory(sessionID, sourceIdentity);
        const pending = this.legacyUpgrades.get(sessionID);
        // An admission saved from another host database file (a backup restored
        // over the path, on an owner that never saw the old file) must not seed
        // this file's replay tail. Treat it as absent, as the other admission
        // readers do by comparing its source digest with the current file.
        const sourceDigest = foldDigest(sourceIdentity);
        const saved = await this.readV3(sessionID);
        const value = saved?.proof.sourceDigest === sourceDigest ? saved : pending?.value;
        if (
            value?.proof.sourceDigest !== sourceDigest ||
            value.replay.floor.kind !== "host-checkpoint" ||
            value.replay.floor.id !== checkpointID ||
            value.replay.withoutRecentContext
        )
            return;
        value.replay.withoutRecentContext = true;
        const payload = encodeAdmissionV3(value);
        this.passRecords.delete(sessionID);
        if (!pending)
            await admissions.set(this.admissionKey(sessionID), {
                payload,
                digest: foldDigest(payload),
            });
        const tail = this.tail(sessionID);
        if (tail)
            await this.retainReplay(
                sessionID,
                value.replay,
                tail.model,
                tail.sourceSeq,
                sourceIdentity,
            );
    }
    private async removeAdmission(key: string): Promise<void> {
        if (this.admissions?.remove) await this.admissions.remove(key);
        else await this.admissions?.set(key, null);
    }
    private async removeLegacyAdmissions(sessionID: string): Promise<void> {
        if (this.admissions) await forgetNativeFoldProvenance(this.admissions, sessionID, true);
    }
    async admits(
        sessionID: string,
        cut: StoreRow<"compaction">,
        reader: V2StoreReader,
    ): Promise<boolean> {
        if (this.options.protocol === 3) {
            const saved = await this.passRecord(sessionID, reader);
            if (!saved || !isLocalCheckpoint(cut) || cut.session_id !== sessionID) return false;
            const proof = saved.proof;
            const source = reader.hostIdentity();
            if (
                proof.sourceDigest !== foldDigest(source) ||
                proof.admissionID !== cut.id ||
                proof.summaryDigest !== foldDigest(cut.data.summary ?? "")
            ) {
                this.report(sessionID, "replay refused: invalid checkpoint floor or provenance");
                return false;
            }
            let replay = saved.replay;
            if (!validFloor(reader, sessionID, replay.floor)) {
                const floor = replay.floor;
                // Editing the inclusive start row changes its content digest,
                // not its proven position. Preserve that coordinate for the
                // shared history rebuild; a missing/replaced row is not a floor.
                const anchor =
                    floor?.kind === "start" &&
                    Number.isSafeInteger(floor.seq) &&
                    floor.after === floor.seq - 1
                        ? reader
                              .range(sessionID, floor.seq - 1, floor.seq)
                              .find(
                                  (row) =>
                                      row.id === floor.id &&
                                      row.session_id === sessionID &&
                                      conversational(row),
                              )
                        : undefined;
                if (!anchor) {
                    this.report(
                        sessionID,
                        "replay refused: invalid checkpoint floor or provenance",
                    );
                    return false;
                }
                replay = { ...replay, floor: floorFor(anchor, "start") };
                this.editedAdmissions.set(sessionID, { original: saved, replay });
                this.staleHeads.add(sessionID);
                this.invalidate(sessionID);
                await this.retainReplay(
                    sessionID,
                    replay,
                    this.tail(sessionID)?.model ?? "",
                    cut.seq - 1,
                    source,
                );
                return false;
            }
            if (
                !this.floorCovered(
                    sessionID,
                    replay.floor,
                    this.historyCoverage(sessionID, reader),
                    replay,
                )
            )
                return false;
            await this.retainReplay(
                sessionID,
                saved.replay,
                this.tail(sessionID)?.model ?? "",
                cut.seq - 1,
                source,
            );
            if (
                proof.historyDigest !==
                historyDigest(reader, sessionID, cut.seq - 1, saved.replay.floor.after)
            ) {
                this.staleHeads.add(sessionID);
                this.invalidate(sessionID);
                this.editedAdmissions.set(sessionID, { original: saved, replay });
                await this.retainReplay(
                    sessionID,
                    saved.replay,
                    this.tail(sessionID)?.model ?? "",
                    cut.seq - 1,
                    source,
                );
                return false;
            }
            await this.storage.supply(
                sessionID,
                cut.id,
                JSON.stringify({
                    source: this.storage.sourceID,
                    sessionID,
                    admissionID: cut.id,
                    summary: cut.data.summary,
                }),
            );
            return true;
        }
        if (!isLocalCheckpoint(cut) || cut.session_id !== sessionID) return false;
        if (isAdmittedLocalCheckpoint(this.storage, sessionID, cut)) return true;
        if (!this.admissions) return false;
        // Persist digests, not the summary or captured message bytes. A matching
        // host-store identity authorizes rebuilding only from that same store.
        try {
            const source = reader.hostIdentity();
            const saved = (await this.admissions.get(this.admissionKey(sessionID))) as
                | { payload: string; digest: string }
                | undefined;
            if (!saved?.payload || saved.digest !== foldDigest(saved.payload)) return false;
            const snapshot = JSON.parse(saved.payload) as DurableSnapshot;
            if (
                snapshot.sourceDigest !== foldDigest(source) ||
                snapshot.sessionID !== sessionID ||
                snapshot.admissionID !== cut.id ||
                snapshot.summaryDigest !== foldDigest(cut.data.summary ?? "")
            )
                return false;
            // The host-store identity can stay the same while hidden row contents
            // change. Compare pre-cut rows before accepting a cold admission;
            // host content-update events invalidate warm admissions without rescanning.
            if (snapshot.historyDigest !== historyDigest(reader, sessionID, cut.seq - 1)) {
                this.staleHeads.add(sessionID);
                this.invalidate(sessionID);
                this.passRecords.delete(sessionID);
                await this.removeAdmission(this.admissionKey(sessionID));
                return false;
            }
            await this.storage.supply(
                sessionID,
                cut.id,
                JSON.stringify({
                    source: this.storage.sourceID,
                    sessionID,
                    admissionID: cut.id,
                    summary: cut.data.summary,
                }),
            );
            return true;
        } catch {
            return false;
        }
    }

    async commitEditedAdmission(sessionID: string): Promise<boolean> {
        const pending = this.editedAdmissions.get(sessionID);
        const admissions = this.admissions;
        if (!pending || !admissions) return false;
        const current = await this.readV3(sessionID);
        // An explicit revocation or a newer writer wins over this prepared pass.
        if (JSON.stringify(current) !== JSON.stringify(pending.original)) return false;
        const reader = this.openReader(sessionID);
        try {
            // A retained replay from another file must not replace the pending one.
            await this.fenceMemory(sessionID, reader.hostIdentity());
            const cut = reader.latestCompaction(sessionID);
            const proof = pending.original.proof;
            const replay = this.tail(sessionID)?.replay ?? pending.replay;
            if (
                !cut ||
                cut.id !== proof.admissionID ||
                !isLocalCheckpoint(cut) ||
                proof.sourceDigest !== foldDigest(reader.hostIdentity()) ||
                proof.summaryDigest !== foldDigest(cut.data.summary ?? "") ||
                !validFloor(reader, sessionID, replay.floor)
            )
                return false;
            const value: AdmissionV3 = {
                ...pending.original,
                replay: {
                    ...replay,
                    controls: controlsThrough(replay.controls, reader, sessionID, cut.seq - 1),
                },
                proof: {
                    ...proof,
                    historyDigest: historyDigest(
                        reader,
                        sessionID,
                        cut.seq - 1,
                        replay.floor.after,
                    ),
                },
            };
            const payload = encodeAdmissionV3(value);
            this.passRecords.delete(sessionID);
            await admissions.set(this.admissionKey(sessionID), {
                payload,
                digest: foldDigest(payload),
            });
            this.editedAdmissions.delete(sessionID);
            return true;
        } finally {
            reader.close();
        }
    }

    cancelEditedAdmission(sessionID: string): void {
        this.editedAdmissions.delete(sessionID);
    }
    /** Prove checkpoint input when another process holds context.db's write lock.
     * Recovery must not change durable provenance, and mismatched native
     * provenance cannot authorize another store or be treated as legacy input.
     */
    async replayAdmission(
        sessionID: string,
        cut: StoreRow<"compaction">,
        reader: V2StoreReader,
    ): Promise<"native" | "legacy" | undefined> {
        if (this.options.protocol === 3) {
            const saved = await this.passRecord(sessionID, reader);
            if (!saved) return "legacy";
            if (saved.proof.admissionID !== cut.id) return "legacy";
            return saved.proof.sourceDigest === foldDigest(reader.hostIdentity()) &&
                saved.proof.summaryDigest === foldDigest(cut.data.summary ?? "") &&
                validFloor(reader, sessionID, saved.replay.floor) &&
                this.floorCovered(
                    sessionID,
                    saved.replay.floor,
                    this.historyCoverage(sessionID, reader),
                    saved.replay,
                ) &&
                saved.proof.historyDigest ===
                    historyDigest(reader, sessionID, cut.seq - 1, saved.replay.floor.after)
                ? "native"
                : undefined;
        }
        if (!isLocalCheckpoint(cut) || cut.session_id !== sessionID) return undefined;
        try {
            const source = reader.hostIdentity();
            const observed = this.sources.get(sessionID);
            if (observed && observed !== source) return undefined;
            if (observed === source && isAdmittedLocalCheckpoint(this.storage, sessionID, cut))
                return "native";
            const saved = (await this.admissions?.get(this.admissionKey(sessionID))) as
                | { payload: string; digest: string }
                | undefined;
            if (!saved) return "legacy";
            if (!saved.payload || saved.digest !== foldDigest(saved.payload)) return undefined;
            const snapshot = JSON.parse(saved.payload) as DurableSnapshot;
            if (snapshot.admissionID !== cut.id) return "legacy";
            if (
                snapshot.sourceDigest !== foldDigest(source) ||
                snapshot.sessionID !== sessionID ||
                snapshot.summaryDigest !== foldDigest(cut.data.summary ?? "") ||
                snapshot.historyDigest !== historyDigest(reader, sessionID, cut.seq - 1)
            )
                return undefined;
            return "native";
        } catch {
            return undefined;
        }
    }
    /** Build the native ingress projection without changing capture state. A
     * refused model change must not invalidate the still-servable old capture.
     */
    replayInput(
        args: {
            sessionID: string;
            cut: StoreRow<"compaction">;
            model: SessionContext["model"];
            reader: V2StoreReader;
            bounded: boolean;
        },
        replayOverride?: ReplayStateV3,
    ): V2Message[] | undefined {
        const { sessionID, cut, model, reader } = args;
        if (!isLocalCheckpoint(cut) || cut.session_id !== sessionID) return undefined;
        let after = -1;
        const retired = instructionRetirement(replayOverride ?? this.tail(sessionID)?.replay);
        if (this.options.protocol === 3) {
            const replay = replayOverride ?? this.tail(sessionID)?.replay;
            if (!replay || !validFloor(reader, sessionID, replay.floor)) return undefined;
            after = restoreAfter(this.storage.db, reader, sessionID, replay.floor);
        } else if (args.bounded && !this.changed.has(sessionID)) {
            const state = readSessionMeta(this.storage.db, sessionID);
            const max = this.storage.db
                .prepare("SELECT COALESCE(MAX(id),0) AS id FROM m0_mutation_log WHERE session_id=?")
                .get(sessionID) as { id: number };
            const boundary = (
                this.storage.db
                    .prepare(
                        "SELECT cached_m0_last_baseline_end_message_id AS id FROM session_meta WHERE session_id=?",
                    )
                    .get(sessionID) as { id: string | null } | undefined
            )?.id;
            if (max.id <= (state.cachedM0MaxMutationId ?? 0) && boundary)
                after = reader.sequenceForId(sessionID, boundary) ?? -1;
        }
        const through = cut.seq - 1;
        const metadata =
            (this.metadataThrough.get(sessionID) ?? -1) >= through
                ? this.metadata.get(sessionID)
                : undefined;
        const required = (
            metadata ??
            reader.rowStampsThrough(
                sessionID,
                through,
                this.options.protocol === 3 ? after : undefined,
            )
        )
            .filter(conversational)
            .filter((row) => !retired(row))
            .filter((row) => row.seq > after && row.seq <= through);
        const tail = this.tail(sessionID);
        let records: readonly Pick<NativeRowRecord, "id" | "data" | "type" | "seq">[];
        if (
            !this.dirty.has(sessionID) &&
            tail?.model === `${model.providerID}/${model.id}` &&
            this.storage.containsRows(
                sessionID,
                required.map((row) => row.id),
            )
        ) {
            records = this.storage.rows(sessionID, after, through);
        } else {
            const cutOff = this.cutOff(sessionID);
            const originNotes = this.originNotes(sessionID);
            records = reader
                .range(sessionID, after, through)
                .filter(conversational)
                .map((row) =>
                    this.record(row, originNotes(this.rendered(row, model, reader, cutOff))),
                );
            const restored = new Set(records.map((row) => row.id));
            if (required.some((row) => !restored.has(row.id))) return undefined;
        }
        const projected = records
            .filter((row) => !retired(row))
            .flatMap((row) => {
                const messages = reviveNative(JSON.parse(row.data) as V2Message[]);
                for (const message of messages) bindNativeRowID(message, row.id, row.seq);
                return messages;
            });
        return this.options.protocol === 3
            ? insertControls(
                  projected,
                  controlsThrough(
                      (replayOverride ?? this.tail(sessionID)?.replay)?.controls ?? [],
                      reader,
                      sessionID,
                      through,
                  ),
                  controlRowID,
              )
            : projected;
    }
    async projectReplay(
        args: Parameters<NativeFoldReplay["replayInput"]>[0],
    ): Promise<V2Message[] | undefined> {
        const replay =
            this.options.protocol === 3
                ? await this.floorState(args.sessionID, args.reader)
                : undefined;
        return this.replayInput(args, replay);
    }
    /** Which rendering an answer the provider cut off gets (see cut-off-rows.ts). */
    private cutOff(sessionID: string): ReturnType<typeof cutOffRenderer> {
        return cutOffRenderer(() => this.storage.db, sessionID);
    }
    private originNotes(sessionID: string) {
        return restoreSessionOriginNotes(() => this.storage.db, sessionID);
    }
    /** `blobs` supplies the payloads of blob-backed attachments from the host's store. */
    private rendered(
        row: StoreRow,
        model: SessionContext["model"],
        blobs: Pick<V2StoreReader, "mediaBlob">,
        cutOff: ReturnType<typeof cutOffRenderer>,
    ): V2Message[] {
        return restoreRow(
            row,
            model,
            readerRestoreMedia(
                blobs,
                (detail) => this.options.log?.(row.session_id, unavailableAttachmentLog(detail)),
                { deferAssets: true },
            ),
            cutOff(row),
        );
    }
    private record(
        row: Pick<StoreRow, "id" | "seq" | "type">,
        messages: readonly V2Message[],
    ): Omit<NativeRowRecord, "revision"> {
        const encoded = encodeNative(messages);
        // Added with `+`, the pieces share a picture's text with the request. A copy is
        // made only when a replay reads the row.
        const data =
            knownTextJsonPieces(encoded)?.reduce((text, piece) => text + piece) ??
            JSON.stringify(encoded);
        return { id: row.id, type: row.type, seq: row.seq, data };
    }
    private records(
        sessionID: string,
        native: readonly V2Message[],
        reader: V2StoreReader,
        selection?: { floor: ReplayFloor; baseline?: string },
    ): Omit<NativeRowRecord, "revision">[] {
        const after = selection
            ? restoreAfter(this.storage.db, reader, sessionID, selection.floor)
            : undefined;
        const candidates = native.flatMap((message, index) => {
            if (
                effortPart(message) ||
                (message.role === "system" && message.content.some((part) => part.type === "tools"))
            )
                return [];
            const originOwner = sessionOriginNoteOwner(message, native[index + 1]);
            if (!selection) return [{ message, originOwner, covered: false }];
            const id = originOwner ?? nativeRowID(message);
            if (
                HEAD_IDS.some((head) => head === id) ||
                (!id &&
                    selection.baseline &&
                    message.role === "user" &&
                    message.content.some(
                        (part) => part.type === "text" && part.text === selection.baseline,
                    ))
            )
                return [];
            const seq =
                id && selection.floor.kind !== "start"
                    ? reader.sequenceForId(sessionID, id)
                    : undefined;
            return [
                {
                    message,
                    originOwner,
                    covered: seq !== undefined && after !== undefined && seq <= after,
                },
            ];
        });
        native = candidates.filter(({ covered }) => !covered).map(({ message }) => message);
        const through = reader.latestSequence(sessionID);
        const retained = this.stampMRU;
        let metadata = this.metadata.get(sessionID);
        if (
            !metadata &&
            retained?.sessionID === sessionID &&
            retained.source === reader.hostIdentity() &&
            retained.after === after &&
            retained.through === through
        ) {
            metadata = retained.rows;
            this.metadata.set(sessionID, metadata);
            this.metadataThrough.set(sessionID, through);
            this.metadataAfter.set(sessionID, after);
        }
        const known = new Set(metadata?.map((row) => row.id));
        if (
            !metadata ||
            this.metadataAfter.get(sessionID) !== after ||
            (this.metadataThrough.get(sessionID) ?? -1) < through ||
            native.some((message) => {
                const id = nativeRowID(message);
                return id !== undefined && !known.has(id);
            })
        ) {
            metadata = reader.rowStampsThrough(sessionID, through, after).filter(conversational);
            this.metadata.set(sessionID, metadata);
            this.metadataThrough.set(sessionID, through);
            this.metadataAfter.set(sessionID, after);
        }
        if (this.options.protocol === 3)
            this.stampMRU = {
                sessionID,
                source: reader.hostIdentity(),
                through,
                after,
                rows: metadata,
            };
        const byID = new Map(metadata.map((row) => [row.id, row]));
        const grouped = new Map<V2RowStamp, V2Message[]>();
        const anchorIndex = native.findIndex((message) => {
            const id = nativeRowID(message);
            return id !== undefined && byID.has(id);
        });
        const leading = native
            .slice(0, anchorIndex < 0 ? native.length : anchorIndex)
            .filter((message) => !nativeRowID(message) && message.role === "system");
        const anchorMessage = native[anchorIndex];
        const anchorID = anchorMessage && nativeRowID(anchorMessage);
        const anchor = anchorID ? byID.get(anchorID) : undefined;
        // A visible window may start after a checkpoint. Its leading systems belong
        // immediately before the nearest anchored row, not the oldest stored system.
        const leadingRows = anchor
            ? metadata
                  .filter((row) => row.type === "system" && row.seq < anchor.seq)
                  .slice(-leading.length)
            : [];
        const leadingIDs = new Map(leading.map((message, i) => [message, leadingRows[i]?.id]));
        let cursor = -1;
        let owner: string | undefined;
        // Apply the summary boundary while binding source rows so id-less tool
        // results use the same owner. Skipped synthetic history and unmatched
        // systems cannot replace it; dropping an assistant already summarized
        // must also drop its results.
        for (const { message, originOwner, covered } of candidates) {
            if (covered) {
                if (message.role !== "tool") owner = undefined;
                continue;
            }
            let id = originOwner ?? nativeRowID(message);
            if (this.options.protocol === 3 && !id && message.role === "system") {
                const text = message.content
                    .filter((part) => part.type === "text")
                    .map((part) => part.text)
                    .join("\n");
                const source = metadata
                    .filter((row) => row.type === "system" && row.seq > cursor)
                    .find((row) =>
                        reader
                            .range(sessionID, row.seq - 1, row.seq)
                            .some((stored) => stored.id === row.id && stored.data.text === text),
                    );
                id = source?.id;
                if (!id) continue;
            }
            if (!id && message.role === "system") {
                if (leadingIDs.has(message)) {
                    id = leadingIDs.get(message);
                    // Without an anchor, a leading system cannot be matched safely to
                    // a stored row. Do not cache it; missing hidden rows are read on restore.
                    if (!id) continue;
                } else id = metadata.find((row) => row.type === "system" && row.seq > cursor)?.id;
            }
            if (!id && message.role === "tool") {
                id = owner;
                if (selection && !id) continue;
            }
            const row = id ? byID.get(id) : undefined;
            if (!row)
                throw new NativeReplayUnavailable("Native carrier has no source row coordinate");
            cursor = row.seq;
            bindNativeRowID(message, row.id, row.seq);
            if (message.role !== "tool") owner = row.id;
            const messages = grouped.get(row) ?? [];
            messages.push(message);
            grouped.set(row, messages);
        }
        return [...grouped].map(([row, messages]) => this.record(row, messages));
    }
    async capture(
        draft: SessionContext,
        native: readonly V2Message[],
        /** `hostIdentity()` of the reader the draft was built from, taken while it was open. */
        draftSourceIdentity: string,
        boundary?: { id: string; summary: string },
        restoredFirstRow?: string,
    ): Promise<void> {
        // Capture is optional and runs after a servable transform. Cache trouble
        // cannot undo that transform or turn a usable request into an interruption.
        const release = this.storage.hold(draft.sessionID);
        let replay: ReplayStateV3 | undefined;
        let capturedIdentity: string | undefined;
        let sourceSeq = -1;
        try {
            rememberHostMedia(native);
            const reader = this.openReader(draft.sessionID);
            try {
                capturedIdentity = reader.hostIdentity();
                // The saved record takes its reasoning controls from the draft and
                // their row coordinates from this reader. The draft was read through
                // the context pass's own reader, opened long before this one, so a
                // database file restored over the host's path in between would pair
                // one file's controls with the other's rows. Compare before anything
                // from this reader is kept; skipping leaves the served request as is.
                if (capturedIdentity !== draftSourceIdentity) {
                    // The file changed under the pass, so whatever an earlier
                    // capture left in memory belongs to the old file too. Drop it
                    // now rather than leave it for a fold or replay on the new one.
                    await this.discardCapture(draft.sessionID);
                    this.reportCaptureReplacement(draft.sessionID);
                    return;
                }
                await this.fenceMemory(draft.sessionID, capturedIdentity);
                // Recorded before the writes for a capture that fails part way,
                // and again after them in case a write evicted the session.
                this.memorySources.set(draft.sessionID, capturedIdentity);
                if (this.options.protocol === 3) {
                    replay = await this.floorState(draft.sessionID, reader, boundary, draft);
                    if (!replay && restoredFirstRow) {
                        const first = reader.page(draft.sessionID, { limit: 1 }).rows[0];
                        // This pass already restored the session from its first
                        // stored row and gave the transform every stored row.
                        // Recheck that the store still starts at that row.
                        if (first?.id === restoredFirstRow)
                            replay = { floor: floorFor(first, "start"), controls: [] };
                    }
                    if (!replay)
                        throw new NativeReplayUnavailable("No usable host replay boundary");
                    // Match stored instruction-update system messages, including
                    // repeated text, against source records before capturing controls.
                    // controls must use those source identities, not a text match.
                    replay = { ...replay, blocked: false };
                }
                let rows = replay
                    ? this.records(draft.sessionID, native, reader, {
                          floor: replay.floor,
                          baseline: this.servedBaseline(draft),
                      })
                    : this.records(draft.sessionID, native, reader);
                if (replay) {
                    const identities = new Map<string, string[]>();
                    const bound = new Set(
                        draft.messages.flatMap((message) => nativeRowID(message) ?? []),
                    );
                    for (const row of rows.filter(
                        (row) => row.type === "system" && !bound.has(row.id),
                    )) {
                        for (const message of reviveNative(JSON.parse(row.data) as V2Message[])) {
                            const key = JSON.stringify(message.content);
                            const found = identities.get(key) ?? [];
                            found.push(row.id);
                            identities.set(key, found);
                        }
                    }
                    const ids = new Set(rows.map((row) => row.id));
                    replay = {
                        ...replay,
                        blocked: false,
                        controls: captureControls(
                            draft,
                            (message) =>
                                nativeRowID(message) ??
                                (message.role === "system"
                                    ? identities.get(JSON.stringify(message.content))?.shift()
                                    : undefined),
                            ids,
                        ),
                    };
                }
                const baseline = this.servedBaseline(draft);
                const through = Math.max(-1, ...rows.map((row) => row.seq));
                sourceSeq = through;
                // The served history head already replaces these rows. Keep only
                // its raw tail; edits and cold restores still read the host store.
                if (boundary && baseline === boundary.summary) {
                    const after = reader.sequenceForId(draft.sessionID, boundary.id);
                    if (after !== undefined) {
                        rows = rows.filter((row) => row.seq > after);
                        this.storage.replaceRows(draft.sessionID, through, rows);
                    }
                }
                const tail: NativeTail = {
                    model: `${draft.model.providerID}/${draft.model.id}`,
                    sourceSeq: through,
                    baseline:
                        typeof baseline === "string"
                            ? baseline
                            : this.tail(draft.sessionID)?.baseline,
                };
                await this.storage.saveTail(draft.sessionID, JSON.stringify(tail), rows);
                this.storage.truncate(draft.sessionID, through);
                this.memorySources.set(draft.sessionID, capturedIdentity);
                this.loaded.set(draft.sessionID, through);
                this.unavailable.delete(draft.sessionID);
                this.changed.delete(draft.sessionID);
                this.staleHeads.delete(draft.sessionID);
            } finally {
                reader.close();
            }
        } catch (error) {
            this.unavailable.add(draft.sessionID);
            this.invalidate(draft.sessionID);
            if (replay) replay = { ...replay, blocked: true };
            if (this.options.protocol === 3)
                this.report(draft.sessionID, `capture unavailable: ${String(error)}`);
        } finally {
            try {
                this.account(draft.sessionID);
            } finally {
                release();
            }
        }
        if (replay) {
            await this.retainReplay(
                draft.sessionID,
                replay,
                `${draft.model.providerID}/${draft.model.id}`,
                sourceSeq,
                // The first lease matched the draft's file to get this far.
                draftSourceIdentity,
            );
            const reader = this.openReader(draft.sessionID);
            try {
                // Read MAX(seq) after retention as before, so a same-file append
                // still counts. Keeping the first lease would hide a replacement.
                const identity = reader.hostIdentity();
                if (identity !== capturedIdentity) {
                    await this.discardCapture(draft.sessionID);
                    this.reportCaptureReplacement(draft.sessionID);
                    return;
                }
                const sourceDigest = foldDigest(identity);
                // Control provenance is small and durable, independent of the
                // optional transcript cache's capacity and eviction callbacks.
                await this.saveCapturedReplay(draft.sessionID, replay, reader, sourceDigest);
                const saved = await this.readV3(draft.sessionID);
                const cut = reader.latestCompaction(draft.sessionID);
                if (
                    saved &&
                    !this.editedAdmissions.has(draft.sessionID) &&
                    cut?.id === saved.proof.admissionID &&
                    (replay.floor.after > saved.replay.floor.after ||
                        !this.floorCovered(
                            draft.sessionID,
                            saved.replay.floor,
                            this.historyCoverage(draft.sessionID, reader),
                            saved.replay,
                        )) &&
                    ((boundary && this.servedBaseline(draft) === boundary.summary) ||
                        (replay.floor.kind === "start" && restoredFirstRow === replay.floor.id))
                ) {
                    if (saved.proof.sourceDigest !== sourceDigest) {
                        this.reportOnce(
                            draft.sessionID,
                            this.reportedForeignRefreshes,
                            "v3 host fold: admission refresh skipped: admission belongs to a different host database file",
                        );
                        return;
                    }
                    const coveredThrough = Math.min(replay.floor.after, cut.seq - 1);
                    const value: AdmissionV3 = {
                        ...saved,
                        replay: {
                            ...replay,
                            // Advancing the conversation floor does not retire a
                            // notice that this pass still served. Restore the rows
                            // the new floor hides until a permitted pass omits them.
                            ...(this.options.deferCoveredInstructionRetirement?.() &&
                            coveredThrough >= 0
                                ? { reclaimCoveredInstructionsThrough: coveredThrough }
                                : {}),
                            controls: controlsThrough(
                                replay.controls,
                                reader,
                                draft.sessionID,
                                cut.seq - 1,
                            ),
                        },
                        proof: {
                            ...saved.proof,
                            historyDigest: historyDigest(
                                reader,
                                draft.sessionID,
                                cut.seq - 1,
                                replay.floor.after,
                            ),
                        },
                    };
                    const payload = encodeAdmissionV3(value);
                    // The refreshed record carries the covered-row coordinate;
                    // what a record without it left out must outlive it.
                    if (!this.rememberLegacyLeftOut(draft.sessionID, saved, reader)) {
                        this.report(
                            draft.sessionID,
                            "admission refresh skipped: the instruction rows an older checkpoint record left out could not be recorded",
                        );
                        return;
                    }
                    this.passRecords.delete(draft.sessionID);
                    await this.admissions?.set(this.admissionKey(draft.sessionID), {
                        payload,
                        digest: foldDigest(payload),
                    });
                }
            } catch (error) {
                this.report(
                    draft.sessionID,
                    `capture provenance update unavailable: ${String(error)}`,
                );
            } finally {
                reader.close();
            }
        }
    }
    /**
     * Releases before this one could not read a request with a session origin note, so they
     * marked its effort controls as unproven, and `/compact` is refused while that mark
     * stands. `capture` lifts the mark, but it does not run while a session is served behind
     * a checkpoint that Magic Context's fallback wrote. For such a session this method reads
     * the effort changes from the request just sent, which holds all the provider has seen.
     */
    async proveBlockedControls(draft: SessionContext, draftSourceIdentity: string): Promise<void> {
        const reader = this.openReader(draft.sessionID);
        try {
            const source = reader.hostIdentity();
            const captured =
                source === draftSourceIdentity
                    ? await this.readCapturedReplay(draft.sessionID, reader)
                    : undefined;
            if (!captured?.blocked) return;
            const ids = draft.messages.flatMap((message) => nativeRowID(message) ?? []);
            const stored = ids.filter((id) => !HEAD_IDS.some((head) => head === id));
            const controls = captureControls(draft, nativeRowID, new Set(stored));
            const proven = { ...captured, controls, blocked: false };
            await this.saveCapturedReplay(draft.sessionID, proven, reader, foldDigest(source));
        } finally {
            reader.close();
        }
    }
    async canReplay(sessionID: string, _reader: V2StoreReader): Promise<boolean> {
        return (
            !this.unavailable.has(sessionID) && typeof (await this.baseline(sessionID)) === "string"
        );
    }
    async supply(args: SupplyArgs): Promise<boolean> {
        const release = this.storage.hold(args.draft.sessionID);
        try {
            return await this.supplyHeld(args);
        } finally {
            try {
                this.account(args.draft.sessionID);
            } finally {
                release();
            }
        }
    }
    private async supplyHeld(args: SupplyArgs): Promise<boolean> {
        const { draft, reader, summary } = args;
        const stored = args.checkpointText ?? summary;
        // The fold below reuses the retained replay, rows and tail; they must
        // come from the file this reader opened.
        const source = reader.hostIdentity();
        await this.fenceMemory(draft.sessionID, source);
        if (this.options.protocol === 3) {
            const refuseSupply = (reason: string, report = true): false => {
                if (args.onRefusal) args.onRefusal(reason);
                else if (report) this.report(draft.sessionID, reason);
                return false;
            };
            if (this.unprovenControls.has(draft.sessionID))
                return refuseSupply(
                    "fold refused: capture controls have not been persisted",
                    false,
                );
            if (
                (await this.admissions?.get(admissionKey(draft.sessionID))) &&
                !(await this.readV3(draft.sessionID))
            )
                return refuseSupply(
                    "fold refused: V2 upgrade has not completed a rebuilding pass",
                    false,
                );
            const running = reader.latestRunningCompaction(draft.sessionID);
            if (args.expectedRunningID !== undefined && running?.id !== args.expectedRunningID)
                return refuseSupply(
                    "fold refused: the queued checkpoint was replaced before admission",
                );
            let replay =
                args.manual?.replay ??
                (await this.floorState(draft.sessionID, reader, undefined, undefined, true));
            if (!running || !replay || replay.blocked)
                return refuseSupply("fold refused: no usable host checkpoint boundary");
            if (this.options.deferCoveredInstructionRetirement?.() && replay.floor.after >= 0) {
                // Keep the covered rows until the request can drop them and any
                // provider-signed reasoning whose signature covers those bytes.
                replay = {
                    ...replay,
                    reclaimCoveredInstructionsThrough: Math.min(
                        replay.floor.after,
                        running.seq - 1,
                    ),
                };
            }
            const liveRetired = retiredLiveInstructionIDs(this.storage.db, draft.sessionID);
            const absentRetired =
                liveRetired.size === 0
                    ? []
                    : reader
                          .instructionRowsThrough(
                              draft.sessionID,
                              reader.latestSequence(draft.sessionID),
                          )
                          .filter(
                              (row) =>
                                  liveRetired.has(row.id) &&
                                  !draft.messages.some(
                                      (message) =>
                                          nativeRowID(message) === row.id ||
                                          (message.role === "system" &&
                                              !nativeRowID(message) &&
                                              message.content
                                                  .map((part) => part.text ?? "")
                                                  .join("") === row.data.text),
                                  ),
                          )
                          .map((row) => row.id);
            // A checkpoint can take ownership of live retirements only when its
            // input already omits those rows. Adoption must not remove instruction
            // rows that are still present in the input.
            if (absentRetired.length > 0)
                replay = {
                    ...replay,
                    retiredInstructionIDs: [
                        ...new Set([...(replay.retiredInstructionIDs ?? []), ...absentRetired]),
                    ],
                };
            // The record written below replaces the stored one. When that is a
            // record without the covered-row coordinate, what it leaves out of
            // the request must outlive it, or the next request could bring
            // those rows back; without that, keep the stored record.
            if (
                !this.rememberLegacyLeftOut(
                    draft.sessionID,
                    await this.readV3(draft.sessionID),
                    reader,
                )
            ) {
                return refuseSupply(
                    "fold refused: the instruction rows an older checkpoint record left out could not be recorded",
                );
            }
            const model = `${draft.model.providerID}/${draft.model.id}`;
            if (!args.manual && this.tail(draft.sessionID)?.model !== model)
                this.storage.replaceRows(
                    draft.sessionID,
                    reader.latestSequence(draft.sessionID),
                    [],
                );
            if (!args.manual)
                await this.retainReplay(
                    draft.sessionID,
                    replay,
                    model,
                    reader.latestSequence(draft.sessionID),
                    source,
                );
            if (!args.manual)
                await this.storage.supply(
                    draft.sessionID,
                    running.id,
                    JSON.stringify({
                        source: this.storage.sourceID,
                        sessionID: draft.sessionID,
                        admissionID: running.id,
                        summary: stored,
                    }),
                );
            const value: AdmissionV3 = {
                version: 3,
                replay,
                proof: {
                    sourceDigest: foldDigest(reader.hostIdentity()),
                    sessionID: draft.sessionID,
                    admissionID: running.id,
                    summaryDigest: foldDigest(stored),
                    historyDigest: historyDigest(
                        reader,
                        draft.sessionID,
                        running.seq - 1,
                        replay.floor.after,
                    ),
                },
            };
            const payload = encodeAdmissionV3(value);
            if (args.manual) {
                const keys = [
                    capturedReplayKey(draft.sessionID),
                    this.admissionKey(draft.sessionID),
                ];
                const old = await Promise.all(keys.map((key) => this.admissions?.get(key)));
                const capture: CapturedReplayV3 = {
                    version: 3,
                    sessionID: draft.sessionID,
                    sourceDigest: foldDigest(reader.hostIdentity()),
                    through: reader.latestSequence(draft.sessionID),
                    replay,
                };
                const capturedPayload = JSON.stringify(capture);
                let written = 0;
                this.passRecords.delete(draft.sessionID);
                try {
                    for (const [index, key] of keys.entries()) {
                        const data = index === 0 ? capturedPayload : payload;
                        await this.admissions?.set(key, {
                            payload: data,
                            digest: foldDigest(data),
                        });
                        written++;
                    }
                    args.manual.commit();
                } catch (error) {
                    // Undo only successful writes so a refused admission leaves
                    // the previously stored replay and checkpoint unchanged.
                    for (let index = written - 1; index >= 0; index--) {
                        const key = keys[index];
                        if (!key) continue;
                        if (old[index] !== undefined) await this.admissions?.set(key, old[index]);
                        else if (this.admissions?.remove) await this.admissions.remove(key);
                        else await this.admissions?.set(key, null);
                    }
                    throw error;
                }
                this.invalidate(draft.sessionID);
                this.cancelLegacyUpgrade(draft.sessionID);
                this.cancelEditedAdmission(draft.sessionID);
                await this.retainReplay(draft.sessionID, replay, model, running.seq - 1, source);
                await this.storage.supply(
                    draft.sessionID,
                    running.id,
                    JSON.stringify({
                        source: this.storage.sourceID,
                        sessionID: draft.sessionID,
                        admissionID: running.id,
                        summary: stored,
                    }),
                );
                return true;
            }
            this.passRecords.delete(draft.sessionID);
            await this.admissions?.set(this.admissionKey(draft.sessionID), {
                payload,
                digest: foldDigest(payload),
            });
            return true;
        }
        const tail = this.tail(draft.sessionID);
        const running = reader.latestRunningCompaction(draft.sessionID);
        const id = running?.id;
        const model = `${draft.model.providerID}/${draft.model.id}`;
        if (!id || (tail && tail.model !== model)) return false;
        const through = reader.latestSequence(draft.sessionID);
        const after = this.dirty.has(draft.sessionID) ? -1 : (tail?.sourceSeq ?? through);
        // An evicted capture is not missing history: the host store remains the
        // source of truth. Admit the checkpoint without copying the whole session
        // back into the cache; restore reads the required rows on the next turn.
        const fresh = tail
            ? reader.range(draft.sessionID, after, through).filter(conversational)
            : [];
        const cutOff = this.cutOff(draft.sessionID);
        const originNotes = this.originNotes(draft.sessionID);
        const records = fresh.map((row) =>
            this.record(row, originNotes(this.rendered(row, draft.model, reader, cutOff))),
        );
        if (this.dirty.has(draft.sessionID))
            this.storage.replaceRows(draft.sessionID, through, records);
        await this.storage.saveTail(
            draft.sessionID,
            JSON.stringify({
                ...tail,
                model,
                baseline: tail?.baseline ?? summary,
                sourceSeq: Math.max(tail?.sourceSeq ?? through, ...fresh.map((row) => row.seq)),
            }),
            records,
        );
        this.memorySources.set(draft.sessionID, source);
        this.dirty.delete(draft.sessionID);
        this.metadata.delete(draft.sessionID);
        this.metadataThrough.delete(draft.sessionID);
        this.loaded.set(draft.sessionID, through);
        const snapshot: Snapshot = {
            source: this.storage.sourceID,
            sessionID: draft.sessionID,
            admissionID: id,
            summary: stored,
        };
        await this.storage.supply(draft.sessionID, id, JSON.stringify(snapshot));
        if (this.admissions) {
            const provenance: DurableSnapshot = {
                sourceDigest: foldDigest(reader.hostIdentity()),
                sessionID: draft.sessionID,
                admissionID: id,
                summaryDigest: foldDigest(stored),
                historyDigest: historyDigest(
                    reader,
                    draft.sessionID,
                    (running?.seq ?? through) - 1,
                ),
            };
            const payload = JSON.stringify(provenance);
            this.passRecords.delete(draft.sessionID);
            await this.admissions.set(this.admissionKey(draft.sessionID), {
                payload,
                digest: foldDigest(payload),
            });
            await this.removeLegacyAdmissions(draft.sessionID);
        }
        return true;
    }
    async restore(
        sessionID: string,
        cut: StoreRow<"compaction">,
        model: string,
        /** `hostIdentity()` of the context pass's reader that read `cut`. */
        passSource: string,
        options: {
            bounded?: boolean;
            after?: number;
            retiredInstructionThrough?: number;
            retiredInstructionIDs?: string[];
            onRestoredAfterSummary?: (id: string) => void;
        } = {},
    ): Promise<V2Message[] | undefined> {
        let replay: ReplayStateV3 | undefined;
        let controls: ReplayStateV3["controls"] = [];
        let after: number | undefined;
        // `cut` came from the pass's reader. Memory, rows and the floor must come
        // from that same file, so memory from another one is dropped first and a
        // reader that opens on another file reads nothing into the request.
        await this.fenceMemory(sessionID, passSource);
        if (this.options.protocol === 3) {
            const reader = this.openReader(sessionID);
            try {
                if (reader.hostIdentity() !== passSource)
                    throw new NativeReplayUnavailable("Host database file changed during restore");
                replay = await this.floorState(sessionID, reader);
                if (replay) {
                    controls = controlsThrough(replay.controls, reader, sessionID, cut.seq - 1);
                    after = restoreAfter(this.storage.db, reader, sessionID, replay.floor);
                }
            } finally {
                reader.close();
            }
            if (!replay) {
                this.report(sessionID, "replay refused: missing usable checkpoint boundary");
                throw new NativeReplayUnavailable("Host checkpoint replay boundary is unavailable");
            }
            options = {
                ...options,
                bounded: false,
                after,
                retiredInstructionThrough: replay.retiredInstructionThrough,
                retiredInstructionIDs: replay.retiredInstructionIDs,
            };
        }
        const release = this.storage.hold(sessionID);
        let result: V2Message[] | undefined;
        try {
            result = await this.restoreHeld(sessionID, cut, model, options, passSource);
        } finally {
            try {
                this.account(sessionID);
            } finally {
                release();
            }
        }
        if (replay) {
            await this.retainReplay(sessionID, replay, model, cut.seq - 1, passSource);
            if (
                result &&
                replay.floor.kind === "summary" &&
                after === replay.floor.seq &&
                after < cut.seq
            )
                options.onRestoredAfterSummary?.(replay.floor.id);
            return result && insertControls(result, controls, controlRowID);
        }
        return result;
    }
    private async restoreHeld(
        sessionID: string,
        cut: StoreRow<"compaction">,
        model: string,
        options: {
            bounded?: boolean;
            after?: number;
            retiredInstructionThrough?: number;
            retiredInstructionIDs?: string[];
        },
        /** The pass's file, which `restore` already checked the memory against. */
        expected: string,
    ): Promise<V2Message[] | undefined> {
        if (!isLocalCheckpoint(cut)) return undefined;
        // Rows read here join the in-memory rows of one file. A reader on another
        // file (exchanged since restore checked) refuses this cached restore; the
        // caller then rebuilds from the host store, which drops the stale memory.
        const open = () => {
            const opened = this.openReader(sessionID);
            if (opened.hostIdentity() !== expected) {
                opened.close();
                throw new NativeReplayUnavailable("Host database file changed during restore");
            }
            this.memorySources.set(sessionID, expected);
            return opened;
        };
        const resolvedModel = {
            providerID: model.slice(0, model.indexOf("/")),
            id: model.slice(model.indexOf("/") + 1),
        };
        const tail = this.tail(sessionID);
        if (tail && tail.model !== model && !(this.options.protocol === 3 && tail.model === ""))
            this.invalidate(sessionID);
        let after = options.after ?? -1;
        let reader: V2StoreReader | undefined;
        try {
            if (options.bounded && options.after === undefined && !this.changed.has(sessionID)) {
                const state = getOrCreateSessionMeta(this.storage.db, sessionID);
                const max = this.storage.db
                    .prepare(
                        "SELECT COALESCE(MAX(id),0) AS id FROM m0_mutation_log WHERE session_id=?",
                    )
                    .get(sessionID) as { id: number };
                const boundary = (
                    this.storage.db
                        .prepare(
                            "SELECT cached_m0_last_baseline_end_message_id AS id FROM session_meta WHERE session_id=?",
                        )
                        .get(sessionID) as { id: string | null } | undefined
                )?.id;
                if (max.id <= (state.cachedM0MaxMutationId ?? 0) && boundary) {
                    after =
                        this.storage.sequenceForID(sessionID, boundary) ??
                        (reader = open()).sequenceForId(sessionID, boundary) ??
                        -1;
                }
            }
            const through = cut.seq - 1;
            let metadata = this.metadata.get(sessionID);
            if (
                !metadata ||
                (this.metadataThrough.get(sessionID) ?? -1) < through ||
                (this.options.protocol === 3 &&
                    this.options.rendersHistory?.(sessionID) &&
                    (this.metadataAfter.get(sessionID) ?? -1) > after)
            ) {
                reader ??= open();
                metadata = reader
                    .rowStampsThrough(
                        sessionID,
                        through,
                        this.options.protocol === 3 ? after : undefined,
                    )
                    .filter(conversational);
                this.metadata.set(sessionID, metadata);
                this.metadataThrough.set(sessionID, through);
                this.metadataAfter.set(sessionID, this.options.protocol === 3 ? after : undefined);
            }
            const required = metadata.filter((row) => row.seq > after && row.seq <= through);
            // Sequence numbers also cover non-message rows. Only explicit source-row
            // membership can certify a sparse or previously trimmed captured interval.
            if (
                this.dirty.has(sessionID) ||
                !tail ||
                ((this.loaded.get(sessionID) ?? -1) < through &&
                    !this.storage.admission(sessionID, cut.id)) ||
                !this.storage.containsRows(
                    sessionID,
                    required.map((row) => row.id),
                )
            ) {
                const source = (reader ??= open());
                const fresh = source.range(sessionID, after, through).filter(conversational);
                const cutOff = this.cutOff(sessionID);
                const originNotes = this.originNotes(sessionID);
                const records = fresh.map((row) =>
                    this.record(
                        row,
                        originNotes(this.rendered(row, resolvedModel, source, cutOff)),
                    ),
                );
                const restored = new Set(records.map((row) => row.id));
                if (required.some((row) => !restored.has(row.id)))
                    throw new NativeReplayUnavailable("Host restore omitted a required source row");
                this.storage.replaceRows(sessionID, through, records, after);
                await this.storage.saveTail(
                    sessionID,
                    JSON.stringify({
                        model,
                        sourceSeq: through,
                        // A checkpoint that stores the note carries no history head.
                        // Seed the served head from Magic Context's own frozen m[0]
                        // instead; older checkpoints stored the head itself.
                        baseline:
                            tail?.baseline ??
                            (isCheckpointNote(cut.data.summary)
                                ? readSessionMeta(
                                      this.storage.db,
                                      sessionID,
                                  ).cachedM0Bytes?.toString("utf8")
                                : cut.data.summary),
                    }),
                    [],
                );
                this.loaded.set(sessionID, through);
                this.dirty.delete(sessionID);
            }
        } finally {
            reader?.close();
        }
        const messages: V2Message[] = [];
        const retired = instructionRetirement(options);
        for (const row of this.storage.rows(sessionID, after, cut.seq - 1)) {
            if (retired(row)) continue;
            const revived = reviveNative(JSON.parse(row.data) as V2Message[]);
            for (const message of revived) bindNativeRowID(message, row.id, row.seq);
            messages.push(...revived);
        }
        return messages;
    }
    async restoreRead(
        sessionID: string,
        cut: StoreRow<"compaction">,
        model: SessionContext["model"],
        /** `hostIdentity()` of the context pass's reader that read `cut`. */
        passSource: string,
        onRestoredAfterSummary?: (id: string) => void,
    ): Promise<V2Message[]> {
        const reader = this.openReader(sessionID);
        try {
            // Rows from another file must not be joined to this pass's draft. The
            // caller refuses the turn as for a missing boundary; the next pass
            // observes the new file and rebuilds.
            if (reader.hostIdentity() !== passSource)
                throw new NativeReplayUnavailable("Host checkpoint replay boundary is unavailable");
            const replay =
                this.options.protocol === 3 ? await this.floorState(sessionID, reader) : undefined;
            if (this.options.protocol === 3 && !replay) {
                this.report(sessionID, "replay refused: missing usable checkpoint boundary");
                throw new NativeReplayUnavailable("Host checkpoint replay boundary is unavailable");
            }
            const retired = instructionRetirement(replay);
            const after = replay
                ? restoreAfter(this.storage.db, reader, sessionID, replay.floor)
                : -1;
            const cutOff = this.cutOff(sessionID);
            const originNotes = this.originNotes(sessionID);
            const messages = reader
                .range(sessionID, after, cut.seq - 1)
                .filter(conversational)
                .filter((row) => !retired(row))
                .flatMap((row) => {
                    const messages = originNotes(this.rendered(row, model, reader, cutOff));
                    for (const message of messages) bindNativeRowID(message, row.id, row.seq);
                    return messages;
                });
            if (replay?.floor.kind === "summary" && after === replay.floor.seq && after < cut.seq)
                onRestoredAfterSummary?.(replay.floor.id);
            return replay
                ? insertControls(
                      messages,
                      controlsThrough(replay.controls, reader, sessionID, cut.seq - 1),
                      controlRowID,
                  )
                : messages;
        } finally {
            reader.close();
        }
    }
    sourceChanged(sessionID: string): boolean {
        return this.changed.has(sessionID) || this.editedAdmissions.has(sessionID);
    }
    needsHeadRebuild(sessionID: string): boolean {
        return this.staleHeads.has(sessionID) || this.editedAdmissions.has(sessionID);
    }
    private clear(sessionID: string): void {
        this.sources.delete(sessionID);
        this.memorySources.delete(sessionID);
        this.metadata.delete(sessionID);
        this.metadataThrough.delete(sessionID);
        this.metadataAfter.delete(sessionID);
        this.metadataAfter.delete(sessionID);
        this.loaded.delete(sessionID);
        this.unavailable.delete(sessionID);
        this.dirty.delete(sessionID);
        this.changed.delete(sessionID);
        this.staleHeads.delete(sessionID);
        this.passRecords.delete(sessionID);
    }
    async forget(sessionID: string): Promise<void> {
        if (this.stampMRU?.sessionID === sessionID) this.stampMRU = undefined;
        this.unprovenControls.delete(sessionID);
        this.reportedCaptureReplacements.delete(sessionID);
        this.reportedForeignRefreshes.delete(sessionID);
        this.cancelLegacyUpgrade(sessionID);
        this.cancelEditedAdmission(sessionID);
        this.cancelPassLeftOut(sessionID);
        // The session id locates the v2 key and matching legacy keys without any
        // prior source observation. Real hosts remove rows instead of leaving tombstones.
        if (this.admissions) await forgetNativeFoldProvenance(this.admissions, sessionID);
        await this.storage.forget(sessionID);
    }
}
