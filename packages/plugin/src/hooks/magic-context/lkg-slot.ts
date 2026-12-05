import { createHash } from "node:crypto";

import { BoundedSessionMap } from "../../shared/bounded-session-map";
import { sessionLog } from "../../shared/logger";
import { clearCapturedLkgMeasurement } from "./lkg-measured-request";
import {
    clearLkgRecoveryPrefixes,
    clearLkgRecoverySession,
    noteLkgCapturedPrefix,
} from "./lkg-recovery-prefix";
import { providerVisibleMessage } from "./provider-visible-parts";
import { resetServedCheckForTest } from "./served-check";
import type { MessageLike } from "./transform-operations";

export interface LkgSlot {
    jsonPrefix: string;
    /** Pi output ownership; null denotes a synthetic entry independent of raw-head trims. */
    piOutputEntryIds?: readonly (string | null)[];
    inputIdSeq: string[];
    inputContentDigests: string[];
    /** Cheap content signatures aligned with `inputIdSeq`, used to reuse digests. */
    inputContentSignatures?: string[];
    lastInputMessageId: string;
    modelKey: string | null;
    providerKey: string | null;
    capturedAt: number;
    rowVersion?: number;
    captureSequence?: number;
    /** Cross-process capture identity; unrelated to the adapter's cancel counter. */
    servedCaptureId?: number;
    /** Coverage of this process's capture, retained for drained marker repair. */
    fullCoverage?: boolean;
    /**
     * Set while the pass that captured this slot has not yet returned it to the
     * host. Such a capture was never served, so the drained marker repair must not
     * certify it. The pass clears it when it returns these bytes.
     */
    servedCaptureWithheld?: boolean;
    /**
     * Set on a slot loaded from storage without positive evidence that its request
     * was dispatched. It certifies nothing and may replay only for exactly the
     * input it was built from, subject to the host's live dispatch checks.
     */
    dispatchUnconfirmed?: boolean;
    /** RFC 8785 message digests for the portable hostCut frontier. */
    inputMoveDigests?: string[];
}

export interface LkgEntryNote {
    pristineTail: MessageLike[];
    entryInputIds: string[];
    entryContentDigests: string[];
    /**
     * Legacy-format digests of the same prefix, present when the slot it was
     * noted against was written before the current digest format.
     */
    entryLegacyContentDigests?: (string | null)[];
    anchorIndex: number;
}

const POSITIONAL_SYSTEM_KEY = "\0mc-system:";

/**
 * Identity used only to match a last-good replay against the current input.
 * Never assign it to a host message's `info.id`, and never tag a message by
 * it: tags are the `§N§` numbers the model passes to `ctx_reduce`, and they
 * must stay keyed by real host message ids so a drop survives restarts.
 */
export function lkgInputIdentity(id: unknown, role: unknown, index: number): string | null {
    if (typeof id === "string" && id.length > 0)
        return id.startsWith(POSITIONAL_SYSTEM_KEY) ? null : id;
    // Content is checked separately by the aligned pristine digest. Position
    // distinguishes repeated announcements without inventing a host message id.
    return role === "system" ? `${POSITIONAL_SYSTEM_KEY}${index}` : null;
}

// One slot must hold any request a provider will accept. Anthropic's limit is
// 32 MB of request JSON, and screenshot-heavy sessions reach it long before the
// token window. Slot size is counted as two heap bytes per JSON character, so a
// 32 MB request needs 64 MiB plus its digests. A smaller cap rejects the
// synchronous capture a rebuilding pass requires, so every such pass is refused
// and the session cannot leave its frozen replay.
const LKG_SINGLE_SLOT_BYTES = 72 * 1024 * 1024;
// Room for two sessions at that size; older slots are evicted first and reload
// from durable storage when needed.
const LKG_TOTAL_BYTES = 160 * 1024 * 1024;
const LKG_METADATA_BYTES = 256;

class MagicContextLkgHeapHolder {
    readonly entries = new Map<string, { slot: LkgSlot; bytes: number; hydrated: boolean }>();
}

const lkgHeapHolder = new MagicContextLkgHeapHolder();
const hydratedReads = new WeakSet<LkgSlot>();
const pendingCaptureGenerations = new Map<string, { generation: number; pending: number }>();
let totalBytes = 0;
const hydrationPassBySession = new BoundedSessionMap<number>(1_000);
const hydrationAttemptBySession = new BoundedSessionMap<number>(1_000);

/**
 * Optional durable backing for slots. Registered by the hook once its database
 * is open; drops clear the durable row and in-memory misses try to hydrate
 * from it, so an applied pass's snapshot survives a process restart. Capture
 * sites write the row themselves (they hold the db handle and must keep the
 * capture path's single-stringify discipline), so the backend only needs
 * load/clear.
 */
export interface LkgPersistenceBackend {
    load(sessionId: string): LkgSlot | undefined;
    clear(sessionId: string, reason?: string): void;
}

let persistenceBackend: LkgPersistenceBackend | undefined;

export function registerLkgPersistence(backend: LkgPersistenceBackend | undefined): void {
    persistenceBackend = backend;
    hydrationPassBySession.clear();
    hydrationAttemptBySession.clear();
}

/** Start a transform pass; a durable miss may be retried only after this event. */
export function beginLkgPass(sessionId: string): void {
    const next = (hydrationPassBySession.peek(sessionId) ?? 0) + 1;
    hydrationPassBySession.set(sessionId, next);
}

function advanceCaptureGeneration(sessionId: string): void {
    const active = pendingCaptureGenerations.get(sessionId);
    if (active) active.generation++;
}

/** Track replacement or invalidation while a callback holds a slot, even if the cache evicts it. */
export function holdLkgCaptureGeneration(sessionId: string) {
    let active = pendingCaptureGenerations.get(sessionId);
    if (!active) {
        active = { generation: 0, pending: 0 };
        pendingCaptureGenerations.set(sessionId, active);
    }
    const state = active;
    const { generation } = state;
    state.pending++;
    return {
        isCurrent: () =>
            state.generation === generation && pendingCaptureGenerations.get(sessionId) === state,
        release: () => {
            if (--state.pending === 0 && pendingCaptureGenerations.get(sessionId) === state)
                pendingCaptureGenerations.delete(sessionId);
        },
    };
}

function slotBytes(slot: LkgSlot): number {
    const digestBytes = slot.inputContentDigests.reduce(
        (total, digest) => total + 2 * digest.length,
        0,
    );
    const ownershipBytes =
        slot.piOutputEntryIds?.reduce((total, id) => total + (id?.length ?? 0) * 2 + 8, 0) ?? 0;
    return 2 * slot.jsonPrefix.length + digestBytes + ownershipBytes + LKG_METADATA_BYTES;
}

export type LkgContentField = string | number | boolean | symbol;

export const LKG_SNAPSHOT_ARRAY = Symbol("array");
export const LKG_SNAPSHOT_OBJECT = Symbol("object");
export const LKG_SNAPSHOT_KEY = Symbol("key");
export const LKG_SNAPSHOT_STRING = Symbol("string");
export const LKG_SNAPSHOT_NUMBER = Symbol("number");
export const LKG_SNAPSHOT_BOOLEAN = Symbol("boolean");
export const LKG_SNAPSHOT_NULL = Symbol("null");
export const LKG_SNAPSHOT_UNDEFINED = Symbol("undefined");

export interface MessageContentSnapshot {
    signature: string;
    fields: LkgContentField[];
}

const FNV1A_32_OFFSET = 0x811c9dc5;
const FNV1A_32_PRIME = 0x01000193;

function updateFnv1a32(hash: number, value: string): number {
    let next = hash;
    for (let index = 0; index < value.length; index += 1) {
        next ^= value.charCodeAt(index);
        next = Math.imul(next, FNV1A_32_PRIME) >>> 0;
    }
    return next;
}

interface MessageContentFieldVisitor {
    field(value: LkgContentField): boolean;
    beginObject(): number | undefined;
    endObject(token: number, entryCount: number): boolean;
}

function isSnapshotObjectChild(value: unknown): boolean {
    return value !== undefined && typeof value !== "function" && typeof value !== "symbol";
}

export function visitMessageContentFields(
    value: unknown,
    visitor: MessageContentFieldVisitor,
): boolean {
    if (value === null) return visitor.field(LKG_SNAPSHOT_NULL);
    if (typeof value === "string") {
        return visitor.field(LKG_SNAPSHOT_STRING) && visitor.field(value);
    }
    if (typeof value === "number") {
        return visitor.field(LKG_SNAPSHOT_NUMBER) && visitor.field(value);
    }
    if (typeof value === "boolean") {
        return visitor.field(LKG_SNAPSHOT_BOOLEAN) && visitor.field(value);
    }
    if (value === undefined || typeof value === "function" || typeof value === "symbol") {
        return visitor.field(LKG_SNAPSHOT_UNDEFINED);
    }
    if (Array.isArray(value)) {
        if (!visitor.field(LKG_SNAPSHOT_ARRAY) || !visitor.field(value.length)) return false;
        for (const item of value) {
            if (!visitMessageContentFields(item, visitor)) return false;
        }
        return true;
    }
    if (typeof value === "object") {
        if (!visitor.field(LKG_SNAPSHOT_OBJECT)) return false;
        const objectToken = visitor.beginObject();
        if (objectToken === undefined) return false;
        let entryCount = 0;
        for (const key in value) {
            if (!Object.hasOwn(value, key)) continue;
            const child = (value as Record<string, unknown>)[key];
            if (!isSnapshotObjectChild(child)) continue;
            entryCount += 1;
            if (
                !visitor.field(LKG_SNAPSHOT_KEY) ||
                !visitor.field(key) ||
                !visitMessageContentFields(child, visitor)
            ) {
                return false;
            }
        }
        return visitor.endObject(objectToken, entryCount);
    }
    return visitor.field(LKG_SNAPSHOT_UNDEFINED);
}

/**
 * The value a content snapshot covers: what the provider receives of a message.
 * Tool-state fields no host sends are left out (see provider-visible-parts.ts),
 * so they are never walked or hashed and a change to them is no change.
 */
export function contentSnapshotValue(value: unknown): unknown {
    if (!value || typeof value !== "object") return value;
    return withoutEmptyUserDiffSummary(providerVisibleMessage(value));
}

function withoutEmptyUserDiffSummary(value: unknown): unknown {
    if (!value || typeof value !== "object") return value;
    const message = value as Partial<MessageLike>;
    const info = message.info as Record<string, unknown> | undefined;
    const summary = info?.summary;
    // OpenCode may attach an empty diff summary to an already-served user message.
    // It does not change provider content. Preserve every nonempty or extended
    // summary so a substantive change still invalidates the captured prefix.
    if (
        !Array.isArray(message.parts) ||
        info?.role !== "user" ||
        summary === null ||
        typeof summary !== "object" ||
        Array.isArray(summary) ||
        Object.keys(summary).length !== 1 ||
        !Array.isArray((summary as { diffs?: unknown }).diffs) ||
        (summary as { diffs: unknown[] }).diffs.length !== 0
    )
        return value;
    return {
        ...message,
        info: Object.fromEntries(Object.entries(info).filter(([key]) => key !== "summary")),
    };
}

export function messageContentFields(message: MessageLike): LkgContentField[] {
    const fields: LkgContentField[] = [];
    const complete = visitMessageContentFields(contentSnapshotValue(message), {
        field(value) {
            fields.push(value);
            return true;
        },
        beginObject() {
            const countIndex = fields.length;
            fields.push(0);
            return countIndex;
        },
        endObject(countIndex, entryCount) {
            fields[countIndex] = entryCount;
            return true;
        },
    });
    if (!complete) throw new Error("message content snapshot traversal stopped unexpectedly");
    return fields;
}

export function signatureForFields(fields: readonly LkgContentField[]): string {
    let hash = FNV1A_32_OFFSET;
    for (const field of fields) {
        const value = typeof field === "symbol" ? (field.description ?? "") : String(field);
        hash = updateFnv1a32(hash, `${typeof field}:${value.length}:`);
        hash = updateFnv1a32(hash, value);
        hash = updateFnv1a32(hash, "\0");
    }
    return hash.toString(16).padStart(8, "0");
}

/** Capture an exact field snapshot plus its compact content-sensitive rolling hash. */
export function messageContentSnapshot(message: MessageLike): MessageContentSnapshot {
    const fields = messageContentFields(message);
    return { signature: signatureForFields(fields), fields };
}

/** Flatten a value into typed tokens while retaining strings without deep copies. */
export function lkgContentFields(value: unknown): LkgContentField[] | null {
    return flattenContentFields(contentSnapshotValue(value));
}

function flattenContentFields(snapshot: unknown): LkgContentField[] | null {
    const fields: LkgContentField[] = [];
    const seen = new WeakSet<object>();
    const visit = (child: unknown): void => {
        if (child === null) fields.push(LKG_SNAPSHOT_NULL);
        else if (typeof child === "string") fields.push(LKG_SNAPSHOT_STRING, child);
        else if (typeof child === "number") fields.push(LKG_SNAPSHOT_NUMBER, child);
        else if (typeof child === "boolean") fields.push(LKG_SNAPSHOT_BOOLEAN, child);
        else if (child === undefined || typeof child === "function" || typeof child === "symbol") {
            fields.push(LKG_SNAPSHOT_UNDEFINED);
        } else if (Array.isArray(child)) {
            if (seen.has(child)) throw new Error("cyclic message");
            seen.add(child);
            fields.push(LKG_SNAPSHOT_ARRAY, child.length);
            for (const item of child) visit(item);
            seen.delete(child);
        } else if (typeof child === "object") {
            if (seen.has(child)) throw new Error("cyclic message");
            seen.add(child);
            const entries = Object.entries(child).filter(
                ([, entry]) =>
                    entry !== undefined && typeof entry !== "function" && typeof entry !== "symbol",
            );
            fields.push(LKG_SNAPSHOT_OBJECT, entries.length);
            for (const [key, entry] of entries) {
                fields.push(LKG_SNAPSHOT_KEY, key);
                visit(entry);
            }
            seen.delete(child);
        } else fields.push(LKG_SNAPSHOT_UNDEFINED);
    };
    try {
        visit(snapshot);
        return fields;
    } catch {
        return null;
    }
}

const DIGEST_TAG_STRING = 1;
const DIGEST_TAG_NUMBER = 2;
const DIGEST_TAG_TRUE = 3;
const DIGEST_TAG_FALSE = 4;
const DIGEST_TAG_OTHER_SYMBOL = 5;
const DIGEST_SYMBOL_TAGS = new Map<symbol, number>([
    [LKG_SNAPSHOT_ARRAY, 16],
    [LKG_SNAPSHOT_OBJECT, 17],
    [LKG_SNAPSHOT_KEY, 18],
    [LKG_SNAPSHOT_STRING, 19],
    [LKG_SNAPSHOT_NUMBER, 20],
    [LKG_SNAPSHOT_BOOLEAN, 21],
    [LKG_SNAPSHOT_NULL, 22],
    [LKG_SNAPSHOT_UNDEFINED, 23],
]);
const DIGEST_CHUNK_BYTES = 64 * 1024;
let digestChunk: Buffer | undefined;

/**
 * The digest a replay compares to decide whether a message is unchanged, so
 * two different token lists must never encode to the same bytes (or a changed
 * message could replay stale content), and it runs over every new or changed
 * message, so it must be cheap per token.
 *
 * sha256 over an unambiguous binary encoding of the tokens: a one-byte tag per
 * token, then for a string its length in UTF-16 units (uint32) and its UTF-16
 * code units (so lone surrogates stay distinct), for a number its float64
 * bytes, and for a marker symbol nothing more. Tokens are packed into a 64 KiB
 * chunk and hashed one chunk at a time; a string too large for the chunk is
 * hashed on its own. Building a text per token and updating the hash three times
 * per token ran at about 44 MB/s on diagnostics-heavy tool parts with about a
 * million tokens each.
 */
export function lkgContentDigestFromFields(fields: readonly LkgContentField[]): string {
    lkgDigestsComputed += 1;
    const hash = createHash("sha256");
    digestChunk ??= Buffer.allocUnsafe(DIGEST_CHUNK_BYTES);
    const chunk = digestChunk;
    let offset = 0;
    const room = (bytes: number): void => {
        if (offset + bytes <= chunk.length) return;
        hash.update(chunk.subarray(0, offset));
        offset = 0;
    };
    const writeString = (tag: number, value: string): void => {
        const bytes = value.length * 2;
        room(5);
        chunk[offset] = tag;
        chunk.writeUInt32LE(value.length, offset + 1);
        offset += 5;
        if (bytes <= chunk.length - offset) {
            chunk.write(value, offset, bytes, "utf16le");
            offset += bytes;
            return;
        }
        hash.update(chunk.subarray(0, offset));
        offset = 0;
        hash.update(Buffer.from(value, "utf16le"));
    };
    for (const field of fields) {
        if (typeof field === "string") {
            writeString(DIGEST_TAG_STRING, field);
        } else if (typeof field === "number") {
            room(9);
            chunk[offset] = DIGEST_TAG_NUMBER;
            chunk.writeDoubleLE(field, offset + 1);
            offset += 9;
        } else if (typeof field === "boolean") {
            room(1);
            chunk[offset] = field ? DIGEST_TAG_TRUE : DIGEST_TAG_FALSE;
            offset += 1;
        } else {
            const tag = DIGEST_SYMBOL_TAGS.get(field);
            if (tag === undefined) {
                writeString(DIGEST_TAG_OTHER_SYMBOL, field.description ?? "");
            } else {
                room(1);
                chunk[offset] = tag;
                offset += 1;
            }
        }
    }
    if (offset > 0) hash.update(chunk.subarray(0, offset));
    return LKG_DIGEST_FORMAT_PREFIX + hash.digest("base64url");
}

/**
 * Marks a digest written by {@link lkgContentDigestFromFields}. Durable slots
 * written before it carry unmarked digests over the whole message in a text
 * encoding (base64url never contains "."), and those are checked with
 * {@link legacyLkgDigestFromFields} instead, so an upgrade does not turn a
 * replayable turn into a refusal. The next healthy capture writes the slot in
 * the current format.
 */
export const LKG_DIGEST_FORMAT_PREFIX = "2.";

export function isLegacyLkgDigest(digest: string): boolean {
    return !digest.startsWith(LKG_DIGEST_FORMAT_PREFIX);
}

/**
 * The digest durable slots carried before {@link LKG_DIGEST_FORMAT_PREFIX}:
 * sha256 of the text `<type>:<length>:<value>\0` per token. Kept only to verify
 * legacy slots; nothing writes it.
 */
export function legacyLkgDigestFromFields(fields: readonly LkgContentField[]): string {
    lkgDigestsComputed += 1;
    let key = "";
    for (const field of fields) {
        const value = typeof field === "symbol" ? (field.description ?? "") : String(field);
        key += `${typeof field}:${value.length}:${value}\0`;
    }
    return createHash("sha256").update(key).digest("base64url");
}

/**
 * The legacy digest of a message: over the whole message, tool metadata
 * included, as slots were written before the provider view; only an empty user
 * diff summary is left out, as it was then.
 */
export function legacyLkgContentDigest(message: unknown): string | null {
    const fields = flattenContentFields(withoutEmptyUserDiffSummary(message));
    return fields ? legacyLkgDigestFromFields(fields) : null;
}

/**
 * Whether tokens match a stored digest in either format. Callers whose tokens
 * are the same in both formats (Pi) use this; the OpenCode entry note keeps a
 * separate legacy digest because its legacy tokens covered the whole message.
 */
export function lkgFieldsMatchDigest(
    fields: readonly LkgContentField[],
    stored: string | undefined,
): boolean {
    if (stored === undefined) return false;
    return isLegacyLkgDigest(stored)
        ? legacyLkgDigestFromFields(fields) === stored
        : lkgContentDigestFromFields(fields) === stored;
}

export interface LkgInputSnapshot {
    id: string;
    fields: readonly LkgContentField[];
}

const digestMemo = new Map<
    string,
    { fields: readonly LkgContentField[]; digest: string; bytes: number }
>();
const DIGEST_MEMO_MAX_BYTES = 16 * 1024 * 1024;
let digestMemoBytes = 0;

/**
 * Id-keyed digest memo, bounded to 16 MiB, that reuses a digest only after an
 * exact typed-field comparison. Entry capture and the entry projection now use
 * {@link LkgEntryDigestCache} instead.
 */
export function memoizedLkgContentDigestFromFields(
    id: string,
    fields: readonly LkgContentField[],
): string {
    const prior = digestMemo.get(id);
    if (prior && equalContentFields(fields, prior.fields)) {
        digestMemo.delete(id);
        digestMemo.set(id, prior);
        return prior.digest;
    }
    const digest = lkgContentDigestFromFields(fields);
    if (prior) {
        digestMemo.delete(id);
        digestMemoBytes -= prior.bytes;
    }
    const bytes =
        128 +
        id.length * 2 +
        fields.reduce<number>(
            (sum, field) => sum + 16 + (typeof field === "string" ? field.length * 2 : 0),
            0,
        );
    if (bytes <= DIGEST_MEMO_MAX_BYTES) {
        while (digestMemoBytes + bytes > DIGEST_MEMO_MAX_BYTES || digestMemo.size >= 20_000) {
            const oldest = digestMemo.entries().next().value;
            if (!oldest) break;
            digestMemo.delete(oldest[0]);
            digestMemoBytes -= oldest[1].bytes;
        }
        digestMemo.set(id, { fields: [...fields], digest, bytes });
        digestMemoBytes += bytes;
    }
    return digest;
}

function equalContentFields(
    left: readonly LkgContentField[],
    right: readonly LkgContentField[],
): boolean {
    // OpenCode retains immutable token arrays for the unchanged prefix of a tail-only
    // request. Reusing the same array needs no element-by-element comparison.
    if (left === right) return true;
    if (left.length !== right.length) return false;
    for (let index = 0; index < left.length; index += 1) {
        if (!Object.is(left[index], right[index])) return false;
    }
    return true;
}

/** Compare captured tokens before reusing digests: a message can change without changing its id. */
export function exactReusablePrefix(
    current: readonly LkgInputSnapshot[],
    prior: readonly LkgInputSnapshot[] | null,
): number {
    if (!prior) return 0;
    let prefix = 0;
    while (
        prefix < current.length &&
        prefix < prior.length &&
        current[prefix]?.id === prior[prefix]?.id &&
        equalContentFields(current[prefix]?.fields ?? [], prior[prefix]?.fields ?? [])
    ) {
        prefix += 1;
    }
    return prefix;
}

export interface LkgDigestEntry {
    id: string;
    signature: string;
    fields: readonly LkgContentField[];
}

export interface LkgDigestPrior {
    ids: readonly string[];
    signatures: readonly string[];
    digests: readonly string[];
}

/**
 * Reuse prior digests for the unchanged id+signature prefix and hash only from
 * the first changed entry. Digest values must match a full recompute.
 */
export function incrementalLkgContentDigests(
    entries: readonly LkgDigestEntry[],
    prior?: LkgDigestPrior,
): { digests: string[]; reusedPrefix: number } {
    const aligned =
        prior !== undefined &&
        prior.ids.length === prior.signatures.length &&
        prior.signatures.length === prior.digests.length;
    let reusedPrefix = 0;
    if (aligned && prior) {
        while (
            reusedPrefix < entries.length &&
            reusedPrefix < prior.ids.length &&
            entries[reusedPrefix]?.id === prior.ids[reusedPrefix] &&
            entries[reusedPrefix]?.signature === prior.signatures[reusedPrefix] &&
            // A legacy-format digest from an older slot is never carried into a
            // new one; a slot holds one format.
            !isLegacyLkgDigest(prior.digests[reusedPrefix] ?? "")
        ) {
            reusedPrefix += 1;
        }
    }
    const digests: string[] = [];
    if (aligned && prior) {
        for (let index = 0; index < reusedPrefix; index += 1) {
            digests.push(prior.digests[index] as string);
        }
    }
    for (let index = reusedPrefix; index < entries.length; index += 1) {
        digests.push(lkgContentDigestFromFields(entries[index]?.fields ?? []));
    }
    return { digests, reusedPrefix };
}

/**
 * Digest what the provider sees of a message to detect input drift before an
 * LKG replay. Fields OpenCode never sends (see provider-visible-parts.ts) are
 * left out, so they cost nothing and a change to them does not block a replay.
 */
export function lkgContentDigest(message: MessageLike): string | null {
    const fields = lkgContentFields(message);
    return fields ? lkgContentDigestFromFields(fields) : null;
}

function touch(
    sessionId: string,
    entry: { slot: LkgSlot; bytes: number; hydrated: boolean },
): void {
    lkgHeapHolder.entries.delete(sessionId);
    lkgHeapHolder.entries.set(sessionId, entry);
}

/**
 * Why {@link captureSlot} would refuse `slot` for `sessionId`, or null when it would
 * take it (subject only to the total heap budget). Kept next to the checks it names so
 * a refusal can say which one fired.
 */
export function lkgSlotRejection(sessionId: string, slot: LkgSlot): string | null {
    if (slot.inputContentDigests.length !== slot.inputIdSeq.length)
        return `digest_count=${slot.inputContentDigests.length} inputs=${slot.inputIdSeq.length}`;
    const emptyDigest = slot.inputContentDigests.findIndex((digest) => digest.length === 0);
    if (emptyDigest >= 0) return `empty_digest_at=${emptyDigest}`;
    if (slot.inputContentSignatures !== undefined) {
        if (slot.inputContentSignatures.length !== slot.inputIdSeq.length)
            return `signature_count=${slot.inputContentSignatures.length} inputs=${slot.inputIdSeq.length}`;
        const emptySignature = slot.inputContentSignatures.findIndex(
            (signature) => signature.length === 0,
        );
        if (emptySignature >= 0) return `empty_signature_at=${emptySignature}`;
    }
    const bytes = slotBytes(slot);
    if (bytes > LKG_SINGLE_SLOT_BYTES) return `slot_bytes=${bytes}`;
    const prior = lkgHeapHolder.entries.get(sessionId);
    if (
        prior?.slot.rowVersion !== undefined &&
        slot.rowVersion !== undefined &&
        (slot.rowVersion < prior.slot.rowVersion ||
            (slot.rowVersion === prior.slot.rowVersion &&
                (slot.captureSequence ?? 0) < (prior.slot.captureSequence ?? 0)))
    ) {
        return `stale row_version=${slot.rowVersion}/${prior.slot.rowVersion} capture_sequence=${slot.captureSequence ?? 0}/${prior.slot.captureSequence ?? 0}`;
    }
    return null;
}

export function captureSlot(sessionId: string, slot: LkgSlot): boolean {
    if (lkgSlotRejection(sessionId, slot) !== null) return false;
    const bytes = slotBytes(slot);
    const prior = lkgHeapHolder.entries.get(sessionId);
    if (prior) totalBytes -= prior.bytes;
    lkgHeapHolder.entries.delete(sessionId);
    while (totalBytes + bytes > LKG_TOTAL_BYTES) {
        const oldest = lkgHeapHolder.entries.keys().next().value as string | undefined;
        if (oldest === undefined) break;
        const evicted = lkgHeapHolder.entries.get(oldest);
        lkgHeapHolder.entries.delete(oldest);
        if (evicted) totalBytes -= evicted.bytes;
    }
    if (totalBytes + bytes > LKG_TOTAL_BYTES) {
        if (prior) {
            lkgHeapHolder.entries.set(sessionId, prior);
            totalBytes += prior.bytes;
        }
        return false;
    }
    const entry = {
        hydrated:
            hydratedReads.has(slot) ||
            (prior?.hydrated === true && prior.slot.jsonPrefix === slot.jsonPrefix),
        slot: {
            ...slot,
            ...(slot.piOutputEntryIds ? { piOutputEntryIds: [...slot.piOutputEntryIds] } : {}),
            inputIdSeq: [...slot.inputIdSeq],
            inputContentDigests: [...slot.inputContentDigests],
            inputMoveDigests: slot.inputMoveDigests ? [...slot.inputMoveDigests] : undefined,
            inputContentSignatures: slot.inputContentSignatures
                ? [...slot.inputContentSignatures]
                : undefined,
        },
        bytes,
    };
    lkgHeapHolder.entries.set(sessionId, entry);
    if (!slot.servedCaptureWithheld) advanceCaptureGeneration(sessionId);
    totalBytes += bytes;
    hydrationAttemptBySession.delete(sessionId);
    noteLkgCapturedPrefix(sessionId);
    return true;
}

/** Install a slot loaded from durable storage, applying the same size bounds. */
function installHydratedSlot(sessionId: string, slot: LkgSlot): boolean {
    const bytes = slotBytes(slot);
    if (bytes > LKG_SINGLE_SLOT_BYTES) return false;
    const prior = lkgHeapHolder.entries.get(sessionId);
    if (prior) totalBytes -= prior.bytes;
    lkgHeapHolder.entries.delete(sessionId);
    while (totalBytes + bytes > LKG_TOTAL_BYTES) {
        const oldest = lkgHeapHolder.entries.keys().next().value as string | undefined;
        if (oldest === undefined) break;
        const evicted = lkgHeapHolder.entries.get(oldest);
        lkgHeapHolder.entries.delete(oldest);
        if (evicted) totalBytes -= evicted.bytes;
    }
    if (totalBytes + bytes > LKG_TOTAL_BYTES) {
        if (prior) {
            lkgHeapHolder.entries.set(sessionId, prior);
            totalBytes += prior.bytes;
        }
        return false;
    }
    const entry = {
        hydrated: true,
        slot: {
            ...slot,
            ...(slot.piOutputEntryIds ? { piOutputEntryIds: [...slot.piOutputEntryIds] } : {}),
            inputIdSeq: [...slot.inputIdSeq],
            inputContentDigests: [...slot.inputContentDigests],
            inputMoveDigests: slot.inputMoveDigests ? [...slot.inputMoveDigests] : undefined,
            inputContentSignatures: slot.inputContentSignatures
                ? [...slot.inputContentSignatures]
                : undefined,
        },
        bytes,
    };
    lkgHeapHolder.entries.set(sessionId, entry);
    totalBytes += bytes;
    return true;
}

function hydrateSlotFromPersistence(sessionId: string): LkgSlot | undefined {
    const backend = persistenceBackend;
    if (!backend) return undefined;
    let loaded: LkgSlot | undefined;
    try {
        loaded = backend.load(sessionId);
    } catch (error) {
        sessionLog(sessionId, "LKG durable hydration failed:", error);
        return undefined;
    }
    if (!loaded) return undefined;
    // Hydration only restores the snapshot. Replay still runs every validity
    // fence a live process would apply, so stale durable bytes are rejected
    // exactly like stale in-memory bytes.
    if (!installHydratedSlot(sessionId, loaded)) return undefined;
    sessionLog(sessionId, "lkg_hydrated_from_disk");
    const entry = lkgHeapHolder.entries.get(sessionId);
    return entry ? copySlotForRead(entry.slot, entry.hydrated) : undefined;
}

function copySlotForRead(slot: LkgSlot, hydrated: boolean): LkgSlot {
    const copy = {
        ...slot,
        ...(slot.piOutputEntryIds ? { piOutputEntryIds: [...slot.piOutputEntryIds] } : {}),
        inputIdSeq: [...slot.inputIdSeq],
        inputContentDigests: [...slot.inputContentDigests],
        inputMoveDigests: slot.inputMoveDigests ? [...slot.inputMoveDigests] : undefined,
        inputContentSignatures: slot.inputContentSignatures
            ? [...slot.inputContentSignatures]
            : undefined,
    };
    if (hydrated) hydratedReads.add(copy);
    return copy;
}

export function getInMemorySlot(sessionId: string): LkgSlot | undefined {
    const entry = lkgHeapHolder.entries.get(sessionId);
    return entry ? copySlotForRead(entry.slot, entry.hydrated) : undefined;
}

/** Hydration is storage evidence, not evidence that this process handed bytes to its host. */
export function isHydratedLkgSlot(sessionId: string): boolean {
    return lkgHeapHolder.entries.get(sessionId)?.hydrated === true;
}

/** Identify a single capture without exposing its mutable slot or hydrating from disk. */
export function getInMemorySlotIdentity(sessionId: string): object | undefined {
    return lkgHeapHolder.entries.get(sessionId);
}

export function getSlot(sessionId: string): LkgSlot | undefined {
    const entry = lkgHeapHolder.entries.get(sessionId);
    if (!entry) {
        const pass = hydrationPassBySession.peek(sessionId);
        if (pass !== undefined) {
            if (hydrationAttemptBySession.peek(sessionId) === pass) return undefined;
            // Mark before loading so thrown/backing-store failures coalesce too.
            hydrationAttemptBySession.set(sessionId, pass);
        }
        return hydrateSlotFromPersistence(sessionId);
    }
    touch(sessionId, entry);
    return copySlotForRead(entry.slot, entry.hydrated);
}

/**
 * Mark the in-memory capture as served once its pass returns it: clear the
 * withheld flag and attach the certificate id allocated at return. Only the same
 * capture (same time and bytes) is changed; a newer capture is left alone.
 */
export function releaseWithheldServedCapture(
    sessionId: string,
    capture: Pick<LkgSlot, "capturedAt" | "jsonPrefix">,
    servedCaptureId: number | undefined,
): boolean {
    const entry = lkgHeapHolder.entries.get(sessionId);
    if (
        !entry ||
        entry.slot.capturedAt !== capture.capturedAt ||
        entry.slot.jsonPrefix !== capture.jsonPrefix
    )
        return false;
    entry.slot = { ...entry.slot, servedCaptureId, servedCaptureWithheld: undefined };
    advanceCaptureGeneration(sessionId);
    return true;
}

/**
 * Remove the in-memory capture if its pass never returned it (still withheld),
 * so the next read loads the last saved request instead. A withheld capture was
 * never sent, so a replay must never serve it. Only the process copy is removed:
 * a withheld capture is never saved, so the durable row still holds the last
 * request sent. Returns whether a capture was removed.
 */
export function discardWithheldServedCapture(sessionId: string): boolean {
    const entry = lkgHeapHolder.entries.get(sessionId);
    if (!entry?.slot.servedCaptureWithheld) return false;
    lkgHeapHolder.entries.delete(sessionId);
    totalBytes -= entry.bytes;
    // The durable row was never consulted for this miss; allow it to load now.
    hydrationAttemptBySession.delete(sessionId);
    return true;
}

/**
 * Undo the in-memory install of a capture whose pass was refused instead of
 * dispatched: put back `prior`, the capture served before it, or leave no slot
 * when there is none. A refused capture was never sent, so neither a replay nor
 * the next pass's entry note may use it. Acts only while `refused` is still the
 * in-memory slot; a newer capture is left alone.
 */
export function restoreRefusedCapture(
    sessionId: string,
    refused: Pick<LkgSlot, "capturedAt" | "jsonPrefix">,
    prior: LkgSlot | undefined,
): boolean {
    const entry = lkgHeapHolder.entries.get(sessionId);
    if (
        !entry ||
        entry.slot.capturedAt !== refused.capturedAt ||
        entry.slot.jsonPrefix !== refused.jsonPrefix
    )
        return false;
    lkgHeapHolder.entries.delete(sessionId);
    totalBytes -= entry.bytes;
    if (prior) installHydratedSlot(sessionId, prior);
    return true;
}

/** Evict only the process copy; durable replay authority is unchanged. */
export function forgetInMemorySlot(sessionId: string): void {
    clearLkgRecoverySession(sessionId);
    const entry = lkgHeapHolder.entries.get(sessionId);
    if (entry) {
        lkgHeapHolder.entries.delete(sessionId);
        totalBytes -= entry.bytes;
    }
}

export function dropSlot(sessionId: string, _reason?: string, certify = true): void {
    advanceCaptureGeneration(sessionId);
    sharedLkgEntryDigests.deleteSession(sessionId);
    clearCapturedLkgMeasurement(sessionId);
    forgetInMemorySlot(sessionId);
    // The durable row must follow the drop: a slot invalidated in memory
    // (model change, reshape, recovery arm, deletion) is equally invalid after
    // a restart. Clear best-effort; a missed clear still meets the replay fences.
    const backend = persistenceBackend;
    if (!backend) return;
    try {
        backend.clear(sessionId, certify ? _reason : undefined);
    } catch (error) {
        sessionLog(sessionId, "LKG durable clear failed:", error);
    }
    const pass = hydrationPassBySession.peek(sessionId);
    if (pass !== undefined) hydrationAttemptBySession.set(sessionId, pass);
}

export function noteEntry(sessionId: string, input: MessageLike[]): LkgEntryNote | null {
    const slot = getSlot(sessionId);
    if (!slot) return null;
    // Covered instructions can still be served from the saved prefix. Their
    // positions and bytes must be proved too, even while transform stages set
    // them aside to keep them out of tagging and ordinary history trimming.
    const messages = input;
    const entryInputIds = messages.map(
        (message, index) => lkgInputIdentity(message.info?.id, message.info?.role, index) ?? "",
    );
    const anchorIndex = entryInputIds.indexOf(slot.lastInputMessageId);
    if (anchorIndex < 0) return null;
    // Digest the whole input, not only the prefix the slot needs: the entry
    // projection later in this pass reads the same messages from the same
    // cache, and a cache stored with only the prefix would make it flatten and
    // hash every message after the anchor again.
    const digests = sharedLkgEntryDigests.digests(sessionId, messages).digests;
    const entryContentDigests: string[] = [];
    for (let index = 0; index <= anchorIndex; index += 1) {
        const digest = digests[index];
        if (digest === null || digest === undefined) return null;
        entryContentDigests.push(digest);
    }
    const pristineTail = structuredClone(messages.slice(anchorIndex + 1)) as MessageLike[];
    // A slot written before the current digest format is verified against
    // legacy digests of the same messages (whole-message tokens, text encoding).
    const entryLegacyContentDigests = slot.inputContentDigests.some(isLegacyLkgDigest)
        ? messages.slice(0, anchorIndex + 1).map((message) => legacyLkgContentDigest(message))
        : undefined;
    return {
        pristineTail,
        entryInputIds,
        entryContentDigests,
        ...(entryLegacyContentDigests ? { entryLegacyContentDigests } : {}),
        anchorIndex,
    };
}

/**
 * Whether `value` flattens to exactly `fields`, the tokens
 * {@link lkgContentFields} produced for it earlier, so the earlier digest is
 * the one a recompute would give.
 *
 * Walks the value the way {@link lkgContentFields} does but builds nothing: an
 * unchanged message costs one visit per token and one string comparison per
 * string, and a string the host hands over again as the same object compares in
 * constant time. A cyclic value never matches, because the walk runs past the
 * end of the finite token list; that and any other failure fall back to
 * flattening, which reports the cycle.
 *
 * Strings that compare equal are written back into `fields`, so the cache holds
 * the newest pass's string objects: the previous pass's copies can be freed,
 * and a second walk over the same messages in the same pass compares them by
 * identity.
 */
function contentMatchesFields(value: unknown, fields: LkgContentField[]): boolean {
    let cursor = 0;
    const visit = (child: unknown): boolean => {
        if (child === null) return fields[cursor++] === LKG_SNAPSHOT_NULL;
        switch (typeof child) {
            case "string": {
                if (fields[cursor] !== LKG_SNAPSHOT_STRING) return false;
                const prior = fields[cursor + 1];
                if (typeof prior !== "string" || prior.length !== child.length) return false;
                if (prior !== child) return false;
                lkgEntryWork.comparedChars += child.length;
                fields[cursor + 1] = child;
                cursor += 2;
                return true;
            }
            case "number":
                if (fields[cursor] !== LKG_SNAPSHOT_NUMBER) return false;
                if (!Object.is(fields[cursor + 1], child)) return false;
                cursor += 2;
                return true;
            case "boolean":
                if (fields[cursor] !== LKG_SNAPSHOT_BOOLEAN || fields[cursor + 1] !== child) {
                    return false;
                }
                cursor += 2;
                return true;
            case "object": {
                if (Array.isArray(child)) {
                    if (fields[cursor] !== LKG_SNAPSHOT_ARRAY) return false;
                    if (fields[cursor + 1] !== child.length) return false;
                    cursor += 2;
                    for (const item of child) {
                        if (!visit(item)) return false;
                    }
                    return true;
                }
                if (fields[cursor] !== LKG_SNAPSHOT_OBJECT) return false;
                // The same entries, in the same order, that Object.entries gives
                // lkgContentFields: own enumerable string keys.
                const keys = Object.keys(child);
                let entryCount = 0;
                for (const key of keys) {
                    if (isSnapshotObjectChild((child as Record<string, unknown>)[key])) {
                        entryCount += 1;
                    }
                }
                if (fields[cursor + 1] !== entryCount) return false;
                cursor += 2;
                for (const key of keys) {
                    const entry = (child as Record<string, unknown>)[key];
                    if (!isSnapshotObjectChild(entry)) continue;
                    if (fields[cursor] !== LKG_SNAPSHOT_KEY || fields[cursor + 1] !== key) {
                        return false;
                    }
                    cursor += 2;
                    if (!visit(entry)) return false;
                }
                return true;
            }
            default:
                // undefined, function, symbol and bigint all flatten to this marker.
                return fields[cursor++] === LKG_SNAPSHOT_UNDEFINED;
        }
    };
    try {
        return visit(contentSnapshotValue(value)) && cursor === fields.length;
    } catch {
        return false;
    } finally {
        lkgEntryWork.comparedFields += Math.min(cursor, fields.length);
    }
}

/**
 * Work the entry digest cache did since the last reset, for tests and the
 * issue 653 benchmark: how many messages were flattened and hashed (and how many
 * string characters that covered), and how many tokens and string characters
 * were compared against retained tokens.
 */
export interface LkgEntryWork {
    flattenedMessages: number;
    flattenedChars: number;
    hashedMessages: number;
    comparedMessages: number;
    comparedFields: number;
    comparedChars: number;
}

const lkgEntryWork: LkgEntryWork = {
    flattenedMessages: 0,
    flattenedChars: 0,
    hashedMessages: 0,
    comparedMessages: 0,
    comparedFields: 0,
    comparedChars: 0,
};

/** @internal */
export function getLkgEntryWorkForTest(): LkgEntryWork {
    return { ...lkgEntryWork };
}

interface LkgEntryCacheEntry {
    /** Exact tokens of the pristine message; never handed out. */
    fields: LkgContentField[];
    digest: string;
    moveDigest?: string;
    bytes: number;
}

interface LkgEntrySession {
    entries: Map<string, LkgEntryCacheEntry>;
    bytes: number;
}

export interface LkgEntryDigestStats {
    reused: number;
    retained: number;
    retainedBytes: number;
}

/** Estimated heap bytes one retained entry holds, counting strings at two bytes per character. */
function lkgEntryBytes(id: string, fields: readonly LkgContentField[]): number {
    // Reserve space for the lazily computed portable SHA-256 digest as well.
    let bytes = id.length * 2 + 310;
    for (const field of fields) {
        bytes += 16;
        if (typeof field === "string") bytes += field.length * 2;
    }
    return bytes;
}

/**
 * Per-message pristine digests for each session, reused from one pass to the
 * next.
 *
 * Tokens cover only what the provider sees of a message (see
 * provider-visible-parts.ts). Each retained message keeps its exact typed
 * tokens. A message reuses its digest only when it has the same id as a
 * retained entry and its visible content still flattens to that entry's tokens, checked by {@link contentMatchesFields}
 * without building anything; neither the id nor the object alone is trusted.
 * Anything else is flattened and hashed. So an ordinary pass flattens and hashes
 * only new or changed messages, and compares the rest at memory speed.
 *
 * Retention is per session. A session keeps entries in message order up to
 * its share of the total budget (the total divided by the number of sessions
 * retained, never more than the per-session cap); when a session joins,
 * sessions above the new share are trimmed rather than dropped. Two large
 * sessions served alternately therefore both keep their entries, instead of
 * evicting each other on every pass, and the total never exceeds its ceiling.
 * Messages beyond a session's share are hashed on every pass.
 */
export class LkgEntryDigestCache {
    private readonly sessions = new Map<string, LkgEntrySession>();
    private totalBytes = 0;

    constructor(
        private readonly limits: {
            sessionMaxBytes: number;
            totalMaxBytes: number;
            maxSessions: number;
        },
    ) {}

    digests(
        sessionId: string,
        messages: readonly MessageLike[],
        portableDigest?: (fields: readonly LkgContentField[]) => string,
    ): {
        digests: (string | null)[];
        moveDigests: Array<(() => string) | undefined>;
        stats: LkgEntryDigestStats;
    } {
        const prior = this.sessions.get(sessionId);
        const sessionCount = this.sessions.size + (prior ? 0 : 1);
        const share = Math.min(
            this.limits.sessionMaxBytes,
            Math.floor(this.limits.totalMaxBytes / Math.min(sessionCount, this.limits.maxSessions)),
        );
        const retained = new Map<string, LkgEntryCacheEntry>();
        const digests: (string | null)[] = [];
        const moveDigests: Array<(() => string) | undefined> = [];
        let reused = 0;
        let size = 0;
        for (const message of messages) {
            const rawId = message.info?.id;
            const id = typeof rawId === "string" ? rawId : "";
            // Both paths cover only what the provider sees (contentSnapshotValue).
            let entry = prior?.entries.get(id);
            if (entry) lkgEntryWork.comparedMessages += 1;
            if (entry && contentMatchesFields(message, entry.fields)) {
                reused += 1;
            } else {
                entry = undefined;
                const fields = lkgContentFields(message);
                lkgEntryWork.flattenedMessages += 1;
                if (fields) {
                    for (const field of fields) {
                        if (typeof field === "string") lkgEntryWork.flattenedChars += field.length;
                    }
                    lkgEntryWork.hashedMessages += 1;
                    entry = {
                        fields,
                        digest: lkgContentDigestFromFields(fields),
                        bytes: lkgEntryBytes(id, fields),
                    };
                }
            }
            digests.push(entry?.digest ?? null);
            if (portableDigest) {
                // These tokens predate tagging edits. contentMatchesFields
                // compared every current provider-visible field to them before
                // either digest could be reused; ids alone never authorize reuse.
                const pristine = entry;
                moveDigests.push(
                    pristine
                        ? () => (pristine.moveDigest ??= portableDigest(pristine.fields))
                        : undefined,
                );
            }
            if (!entry || retained.has(id) || size + entry.bytes > share) continue;
            retained.set(id, entry);
            size += entry.bytes;
        }
        this.store(sessionId, retained, size, share);
        return {
            digests,
            moveDigests,
            stats: { reused, retained: retained.size, retainedBytes: size },
        };
    }

    private store(
        sessionId: string,
        entries: Map<string, LkgEntryCacheEntry>,
        bytes: number,
        share: number,
    ): void {
        const prior = this.sessions.get(sessionId);
        if (prior) {
            this.totalBytes -= prior.bytes;
            this.sessions.delete(sessionId);
        }
        if (entries.size === 0) return;
        while (this.sessions.size >= this.limits.maxSessions) {
            const oldest = this.sessions.entries().next().value;
            if (!oldest) break;
            this.totalBytes -= oldest[1].bytes;
            this.sessions.delete(oldest[0]);
        }
        // Sessions retained when there were fewer of them may hold more than
        // the share now; keep the leading entries that fit.
        for (const other of this.sessions.values()) {
            if (other.bytes <= share) continue;
            let kept = 0;
            for (const [id, entry] of other.entries) {
                if (kept + entry.bytes > share) other.entries.delete(id);
                else kept += entry.bytes;
            }
            this.totalBytes -= other.bytes - kept;
            other.bytes = kept;
        }
        while (this.totalBytes + bytes > this.limits.totalMaxBytes) {
            const oldest = this.sessions.entries().next().value;
            if (!oldest) break;
            this.totalBytes -= oldest[1].bytes;
            this.sessions.delete(oldest[0]);
        }
        this.sessions.set(sessionId, { entries, bytes });
        this.totalBytes += bytes;
    }

    /** Retained bytes per session and in total, for tests and diagnostics. */
    stats(): { totalBytes: number; sessions: Array<{ sessionId: string; bytes: number }> } {
        return {
            totalBytes: this.totalBytes,
            sessions: [...this.sessions].map(([sessionId, session]) => ({
                sessionId,
                bytes: session.bytes,
            })),
        };
    }

    deleteSession(sessionId: string): void {
        const session = this.sessions.get(sessionId);
        if (!session) return;
        this.totalBytes -= session.bytes;
        this.sessions.delete(sessionId);
    }

    clear(): void {
        this.sessions.clear();
        this.totalBytes = 0;
    }
}

/**
 * Ceiling for the cache {@link noteEntry} and the transform's entry projection
 * share. One session may use up to half of it, so two large sessions served
 * alternately both stay resident; a 64 MiB total used to make two sessions of
 * over 32 MiB evict each other on every pass.
 */
export const LKG_ENTRY_CACHE_TOTAL_BYTES = 256 * 1024 * 1024;
export const LKG_ENTRY_CACHE_SESSION_BYTES = 128 * 1024 * 1024;
const LKG_ENTRY_CACHE_MAX_SESSIONS = 16;

export const sharedLkgEntryDigests = new LkgEntryDigestCache({
    sessionMaxBytes: LKG_ENTRY_CACHE_SESSION_BYTES,
    totalMaxBytes: LKG_ENTRY_CACHE_TOTAL_BYTES,
    maxSessions: LKG_ENTRY_CACHE_MAX_SESSIONS,
});

let lkgDigestsComputed = 0;

/** @internal sha256 digests computed since the last reset. */
export function getLkgDigestsComputedForTest(): number {
    return lkgDigestsComputed;
}

export function resetLkgSlotsForTest(): void {
    clearLkgRecoveryPrefixes();
    // A simulated restart forgets what this process served, as a real one does.
    resetServedCheckForTest();
    digestMemo.clear();
    digestMemoBytes = 0;
    sharedLkgEntryDigests.clear();
    for (const key of Object.keys(lkgEntryWork) as Array<keyof LkgEntryWork>) {
        lkgEntryWork[key] = 0;
    }
    lkgDigestsComputed = 0;
    lkgHeapHolder.entries.clear();
    pendingCaptureGenerations.clear();
    totalBytes = 0;
    persistenceBackend = undefined;
    hydrationPassBySession.clear();
    hydrationAttemptBySession.clear();
}

export interface LkgSlotHeapStats {
    count: number;
    totalBytes: number;
    sessions: Array<{ sessionId: string; bytes: number }>;
}

/** Live process-resident LKG ownership used by the opt-in heap diagnostic RPC. */
export function getLkgSlotHeapStats(): LkgSlotHeapStats {
    return {
        count: lkgHeapHolder.entries.size,
        totalBytes,
        sessions: [...lkgHeapHolder.entries].map(([sessionId, entry]) => ({
            sessionId,
            bytes: entry.bytes,
        })),
    };
}

export function getLkgSlotStatsForTest(): { totalBytes: number; count: number } {
    const { totalBytes: bytes, count } = getLkgSlotHeapStats();
    return { totalBytes: bytes, count };
}

export const __resetLkgSlotStoreForTest = resetLkgSlotsForTest;
