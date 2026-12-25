/**
 * Host rows that keep a raw-message ordinal but never reach the provider under
 * their own message id.
 *
 * OpenCode 2 stores instruction updates ("Today's date is now: ...", changed
 * AGENTS.md files) as `system` rows in `session_message`. They are part of the
 * raw-message ordinal space, yet the host renders them into the request draft as
 * an id-less system message. A compartment that ends on such a row names a
 * boundary no request ever contains, so every trim that looks the boundary up by
 * id fails and injection falls back to serving the whole history raw.
 *
 * The rule, matching the Pi adapter's handling of transcript system entries:
 * ordinals stay continuous, but such a row is never a compartment boundary. A
 * boundary always lands on a row the host serves with its id; an unserved row at
 * the edge of a compartment stays in the raw tail instead.
 *
 * Only the OpenCode 2 store projection marks rows. The flag is a non-enumerable
 * property so v1 and Pi objects, their JSON fixtures and golden outputs are
 * unchanged.
 */

import type { ReplayDocument } from "../../features/magic-context/storage-replay-document";
import type { MessageLike } from "./tag-messages";

/**
 * A staged row edit. Its decisions are saved only after the pass's dependent
 * reasoning decisions, in the same replay-document update as the rest of the
 * pass's instruction-row decisions, and only once nothing can refuse the pass.
 */
export interface HostRowReclaim {
    edits: readonly MessageLike[];
    /** Whether `record` has anything to add: this pass retires rows or turns covered rows on. */
    hasDecisions: boolean;
    /** Add this pass's retirement decisions to `doc`; false when it needs no change. */
    record(doc: ReplayDocument): boolean;
    /** Mark the served rows as retired, once `record`'s update is saved. */
    markRetired(): void;
    /**
     * Save state that no request depends on. Called after the pass's last
     * point where it can still be stopped before its request is sent. Best
     * effort: it never throws and its failure never stops the request; a
     * later pass tries again.
     */
    settle?(): void;
}

const HOST_UNSERVED_ROW = "hostUnservedRow";

/** Mark a raw message (or a chunk line derived from one) as a row the host never serves by id. */
export function markHostUnservedRow<T extends object>(target: T): T {
    Object.defineProperty(target, HOST_UNSERVED_ROW, {
        value: true,
        enumerable: false,
        configurable: true,
    });
    return target;
}

export function isHostUnservedRow(value: unknown): boolean {
    return (
        typeof value === "object" &&
        value !== null &&
        (value as Record<string, unknown>)[HOST_UNSERVED_ROW] === true
    );
}

/**
 * Move an exclusive end ordinal back so the last included ordinal is a row the
 * host serves. `floor` is the smallest ordinal the range may still include; the
 * result never drops below it, so an all-unserved range becomes empty rather
 * than reaching into history that is already summarized.
 */
export function retreatPastHostUnservedRows(
    messages: ReadonlyArray<{ ordinal: number }>,
    exclusiveEnd: number,
    floor: number,
): number {
    if (!messages.some(isHostUnservedRow)) return exclusiveEnd;
    const byOrdinal = new Map(messages.map((message) => [message.ordinal, message]));
    let end = exclusiveEnd;
    while (end - 1 >= floor && isHostUnservedRow(byOrdinal.get(end - 1))) end -= 1;
    return end;
}

/**
 * Pull the final compartment's end back onto the nearest row the host serves.
 * Only the final compartment defines the boundary a request is trimmed at; an
 * earlier compartment's end is followed by the next compartment's start, so
 * moving it would open a gap. A final compartment made only of unserved rows is
 * dropped: those rows stay raw and the next historian run covers them.
 */
export function snapTerminalCompartmentToServedRow<
    T extends { startMessage: number; endMessage: number; endMessageId: string },
>(
    compartments: readonly T[],
    lines: ReadonlyArray<{ ordinal: number; messageId: string }>,
): { compartments: T[]; snapped: boolean } {
    if (!lines.some(isHostUnservedRow)) return { compartments: [...compartments], snapped: false };
    const byOrdinal = new Map(lines.map((line) => [line.ordinal, line]));
    const result = [...compartments];
    let snapped = false;
    while (result.length > 0) {
        const last = result[result.length - 1];
        if (!isHostUnservedRow(byOrdinal.get(last.endMessage))) break;
        snapped = true;
        let served: { ordinal: number; messageId: string } | undefined;
        for (let ordinal = last.endMessage - 1; ordinal >= last.startMessage; ordinal -= 1) {
            const line = byOrdinal.get(ordinal);
            if (line && !isHostUnservedRow(line)) {
                served = line;
                break;
            }
        }
        if (!served) {
            result.pop();
            continue;
        }
        result[result.length - 1] = {
            ...last,
            endMessage: served.ordinal,
            endMessageId: served.messageId,
        };
        break;
    }
    return { compartments: result, snapped };
}

/** An id-less system message is the host's rendering of an unserved instruction row. */
export function isHostRenderedSystemMessage(message: {
    info: { id?: unknown; role?: unknown };
}): boolean {
    const id = message.info.id;
    return (typeof id !== "string" || id.length === 0) && message.info.role === "system";
}

/** A host carrier shares its owner's store row but needs a separate replay identity. */
export const HOST_ORIGIN_NOTE_REPLAY_PREFIX = "\0mc-origin-note:";

export function hostOriginNoteReplayID(
    info: Record<string, unknown> | undefined,
): string | undefined {
    if (info?.role !== "user" || info.id !== undefined) return undefined;
    const owner = info?.hostOriginNoteOwner;
    return typeof owner === "string" ? `${HOST_ORIGIN_NOTE_REPLAY_PREFIX}${owner}` : undefined;
}

const COVERED_INSTRUCTION_ROW = "coveredInstructionRow";
const INSTRUCTION_ROW_SOURCE = "instructionRowSource";
const HOST_INSTRUCTION_ROW = "hostInstructionRow";
const RETIRED_INSTRUCTION_ROW = "retiredInstructionRow";

/**
 * Attach the stored instruction row a host-rendered message came from. The
 * property is non-enumerable so it never reaches the request bytes or the
 * last-good request's identity; only Magic Context's own lookups read it.
 */
export function markHostInstructionRow(target: object, row: unknown): void {
    Object.defineProperty(target, HOST_INSTRUCTION_ROW, {
        value: row,
        enumerable: false,
        configurable: true,
    });
}

export function hostInstructionRow(target: object): unknown {
    return (target as Record<string, unknown>)[HOST_INSTRUCTION_ROW];
}

export function hostInstructionRowID(target: object): string | undefined {
    const row = hostInstructionRow(target) as { id?: unknown } | undefined;
    return typeof row?.id === "string" && row.id.length > 0 ? row.id : undefined;
}

/** Mark only a retirement whose replay decision is already durable. */
export function markRetiredInstructionRow(target: object): void {
    Object.defineProperty(target, RETIRED_INSTRUCTION_ROW, {
        value: true,
        enumerable: false,
        configurable: true,
    });
}

export function isRetiredInstructionRow(target: object): boolean {
    return (target as Record<string, unknown>)[RETIRED_INSTRUCTION_ROW] === true;
}

/**
 * Mark an id-less instruction message that OpenCode 2's context hook restored
 * from before the history boundary. After a host checkpoint the host no longer
 * sends those rows, so the hook restores them, and the transform decides whether
 * this session serves them (see storage-host-instruction-retention.ts).
 * Non-enumerable, like `markHostUnservedRow`, so the request bytes are unchanged.
 */
export function markCoveredInstructionRow<T extends object>(target: T): T {
    Object.defineProperty(target, COVERED_INSTRUCTION_ROW, {
        value: true,
        enumerable: false,
        configurable: true,
    });
    return target;
}

export function isCoveredInstructionRow(value: unknown): boolean {
    return (
        typeof value === "object" &&
        value !== null &&
        (value as Record<string, unknown>)[COVERED_INSTRUCTION_ROW] === true
    );
}

/**
 * Attach the stored row that OpenCode 2's context hook restored a message from.
 * The row in `markHostInstructionRow` is found again by text and order and can be
 * missing or wrong when several rows have the same text; this one is exact.
 * Non-enumerable, like the marks above, so the request bytes are unchanged.
 */
export function markInstructionRowSource<T extends object>(target: T, row: object): T {
    Object.defineProperty(target, INSTRUCTION_ROW_SOURCE, {
        value: row,
        enumerable: false,
        configurable: true,
    });
    return target;
}

export function instructionRowSource(target: object): object | undefined {
    return (target as Record<string, unknown>)[INSTRUCTION_ROW_SOURCE] as object | undefined;
}

/**
 * Remove the messages whose `info` carries the covered-instruction mark and
 * return them in order. The array keeps every other message in place.
 */
export function takeCoveredInstructionRows<T extends { info: object }>(messages: T[]): T[] {
    const taken = messages.filter((message) => isCoveredInstructionRow(message.info));
    if (taken.length > 0) {
        const kept = messages.filter((message) => !isCoveredInstructionRow(message.info));
        messages.splice(0, messages.length, ...kept);
    }
    return taken;
}

/**
 * A deep copy of `messages` that a pass can start again from. `structuredClone`
 * drops non-enumerable fields, and `info` carries some that decide how a pass
 * treats a message: the instruction-row marks above, and on OpenCode 2 the time
 * a message was created (hidden when time markers are off). The copy keeps every
 * such field, still non-enumerable, so the request bytes don't change.
 */
export function cloneWithHiddenInfo<T extends { info: object }>(messages: T[]): T[] {
    const copy = structuredClone(messages);
    messages.forEach((message, index) => {
        const copied = copy[index];
        if (!copied) return;
        for (const [key, field] of Object.entries(Object.getOwnPropertyDescriptors(message.info)))
            if (!field.enumerable)
                Object.defineProperty(copied.info, key, {
                    ...field,
                    value: structuredClone(field.value),
                });
    });
    return copy;
}
