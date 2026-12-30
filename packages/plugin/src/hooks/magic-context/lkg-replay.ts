import { piModelRefToCanonical } from "../../shared/harness-provider-map";
import {
    hostInstructionRowID,
    hostOriginNoteReplayID,
    isCoveredInstructionRow,
    isRetiredInstructionRow,
    markCoveredInstructionRow,
    markHostInstructionRow,
} from "./host-served-rows";
import { knownTextJsonPieces } from "./known-texts";
import { claimLkgRequestIdentity, noteCapturedLkgRequest } from "./lkg-measured-request";
import {
    captureSlot,
    dropSlot,
    getSlot,
    LkgEntryDigestCache,
    type LkgEntryDigestStats,
    type LkgEntryNote,
    type LkgSlot,
    lkgContentDigest,
    lkgInputIdentity,
    lkgReplayFloors,
    noteEntry,
    POSITIONAL_SYSTEM_KEY,
    sharedLkgEntryDigests,
    unchangedLkgInputRows,
} from "./lkg-slot";
import { assertOpenAiCompatAdjacency } from "./openai-compat-adjacency";
import { providerVisibleMessage } from "./provider-visible-parts";
import type { MessageLike } from "./transform-operations";

export interface LkgModelKeys {
    modelKey: string | null;
    providerKey: string | null;
}

function canonicalLkgModelKeys(modelKey: string | null, providerKey: string | null): LkgModelKeys {
    const canonicalModelKey = modelKey ? piModelRefToCanonical(modelKey) : null;
    const slash = canonicalModelKey?.indexOf("/") ?? -1;
    return {
        modelKey: canonicalModelKey,
        providerKey:
            slash > 0 && canonicalModelKey ? canonicalModelKey.slice(0, slash) : providerKey,
    };
}

export function resolveLkgModelKeys(messages: MessageLike[]): LkgModelKeys {
    for (let index = messages.length - 1; index >= 0; index -= 1) {
        const info = messages[index]?.info as Record<string, unknown> | undefined;
        const nested = info?.model;
        if (nested && typeof nested === "object") {
            const provider = (nested as Record<string, unknown>).providerID;
            const model = (nested as Record<string, unknown>).modelID;
            if (typeof provider === "string" && typeof model === "string") {
                return canonicalLkgModelKeys(`${provider}/${model}`, provider);
            }
        }
        const provider = info?.providerID;
        const model = info?.modelID;
        if (typeof provider === "string" && typeof model === "string") {
            return canonicalLkgModelKeys(`${provider}/${model}`, provider);
        }
    }
    return { modelKey: null, providerKey: null };
}

export interface LkgEntryProjection {
    hostSystemID?: string;
    id: string | null;
    role: string | undefined;
    synthetic: boolean;
    timeCreated: number | null;
    finish: unknown;
    hasIncompleteTool: boolean;
    /** Immutable entry digest, exposed non-enumerably without retaining the live message. */
    contentDigest?: () => string | null;
    /** Digest for this input row with empty parts; usable only when its matching store row is retired. */
    retiredContentDigest?: () => string | null;
}

export function projectLkgEntry(messages: MessageLike[]): LkgEntryProjection[] {
    return projectEntryWithDigests(messages, messages.map(lkgContentDigest));
}

/**
 * Project each pass's pristine input with per-message digests reused from the
 * previous pass. Reuse needs the exact retained tokens of a message, not its id
 * or a rolling hash; see {@link LkgEntryDigestCache}. By default the projector
 * shares the cache {@link noteEntry} fills earlier in the same pass, so the
 * messages it already digested are only compared again. An explicit `maxBytes`
 * gives the projector its own cache bounded to that many bytes.
 */
export function createLkgEntryProjector(
    options: { maxBytes?: number; onReuse?: (stats: LkgEntryDigestStats) => void } = {},
) {
    const cache =
        options.maxBytes === undefined
            ? sharedLkgEntryDigests
            : new LkgEntryDigestCache({
                  sessionMaxBytes: options.maxBytes,
                  totalMaxBytes: options.maxBytes,
                  maxSessions: 16,
              });
    return (sessionId: string, messages: MessageLike[]): LkgEntryProjection[] => {
        const { digests, stats } = cache.digests(sessionId, messages);
        options.onReuse?.(stats);
        return projectEntryWithDigests(messages, digests);
    };
}

/** A failed call has ended as well: its error is the result the provider gets. */
function toolCallHasEnded(state: unknown): boolean {
    if (!state || typeof state !== "object") return false;
    const status = (state as Record<string, unknown>).status;
    return status === "completed" || status === "error";
}

function projectEntryWithDigests(
    messages: MessageLike[],
    digests: readonly (string | null)[],
): LkgEntryProjection[] {
    return messages.map((message, index) => {
        const info = messageInfo(message);
        const time = info.time;
        const timeRecord =
            time && typeof time === "object" ? (time as Record<string, unknown>) : null;
        const timeCandidates = [
            timeRecord?.created,
            info.timeCreated,
            info.time_created,
            info.createdAt,
            info.created_at,
        ];
        let timeCreated: number | null = null;
        for (const value of timeCandidates) {
            if (typeof value === "number" && Number.isFinite(value)) {
                timeCreated = value;
                break;
            }
        }
        let hasIncompleteTool = false;
        for (const rawPart of messageParts(message)) {
            if (!rawPart || typeof rawPart !== "object") continue;
            const part = rawPart as Record<string, unknown>;
            if (part.type !== "tool" || part.providerExecuted === true) continue;
            if (!toolCallHasEnded(part.state)) {
                hasIncompleteTool = true;
                break;
            }
        }
        const noteID = hostOriginNoteReplayID(info);
        const id = noteID ?? info.id;
        const projection: LkgEntryProjection = {
            id: typeof id === "string" && id.length > 0 ? id : null,
            ...(message.info.hostSystemID ? { hostSystemID: message.info.hostSystemID } : {}),
            role: typeof info.role === "string" ? info.role : undefined,
            synthetic: noteID !== undefined || info.synthetic === true,
            timeCreated,
            finish: info.finish,
            hasIncompleteTool,
        };
        // Tagging and heuristic edits mutate these same objects later in the pass.
        // Replay sees pristine host inputs, so bind the capture to those entry bytes.
        const contentDigest = digests[index] ?? null;
        Object.defineProperty(projection, "contentDigest", {
            value: () => contentDigest,
            enumerable: false,
        });
        if (isCoveredInstructionRow(message.info)) markCoveredInstructionRow(projection);
        const instructionID = hostInstructionRowID(message.info);
        if (instructionID) {
            markHostInstructionRow(projection, { id: instructionID });
            const retiredDigest = lkgContentDigest({ ...message, parts: [] });
            Object.defineProperty(projection, "retiredContentDigest", {
                value: () => retiredDigest,
                enumerable: false,
            });
        }
        return projection;
    });
}

export interface LkgCaptureInput {
    /**
     * Save the complete returned array, not just an early stable anchor. A
     * `changeable` copy may lose its end: when the host has changed a row behind
     * that anchor, the replay ends the copy before the row and sends the host's
     * rows from there. Any other change to a saved row prevents the replay.
     */
    completeOutput?: boolean | "changeable";
    sessionId: string;
    input: LkgEntryProjection[] | MessageLike[];
    output: MessageLike[];
    modelKey: string | null;
    providerKey: string | null;
    capturedAt?: number;
    systemPromptTokens?: number;
    agentName?: string;
}

export type LkgValidationFailure =
    | "lkg_model_mismatch"
    | "lkg_invalidated_reshape"
    | "lkg_content_mismatch"
    | "lkg_unsafe_seam"
    | "lkg_seam_invalid"
    | "lkg_anthropic_reasoning_run_invalid";

function recordValue(info: unknown, key: string): unknown {
    return info && typeof info === "object" ? (info as Record<string, unknown>)[key] : undefined;
}

function messageInfo(message: MessageLike): Record<string, unknown> {
    if (message.info && typeof message.info === "object")
        return message.info as Record<string, unknown>;
    return message as unknown as Record<string, unknown>;
}

function messageParts(message: MessageLike): unknown[] {
    return Array.isArray(message.parts) ? message.parts : [];
}

function isSynthetic(message: MessageLike): boolean {
    return recordValue(messageInfo(message), "synthetic") === true;
}

function hasSyntheticParts(message: MessageLike): boolean {
    const parts = messageParts(message);
    return (
        parts.length > 0 &&
        parts.every((part) => {
            return Boolean(
                part &&
                    typeof part === "object" &&
                    (part as Record<string, unknown>).synthetic === true,
            );
        })
    );
}

function isSyntheticOutput(message: MessageLike): boolean {
    return isSynthetic(message) || hasSyntheticParts(message);
}

function messageRole(message: MessageLike): string | undefined {
    const infoRole = recordValue(messageInfo(message), "role");
    if (typeof infoRole === "string") return infoRole;
    const role = recordValue(message, "role");
    return typeof role === "string" ? role : undefined;
}

function messageId(message: MessageLike): string | null {
    const info = messageInfo(message);
    const id =
        hostOriginNoteReplayID(info) ?? recordValue(info, "id") ?? recordValue(message, "id");
    return typeof id === "string" && id.length > 0 ? id : null;
}

function latestAssistant(messages: LkgEntryProjection[]): LkgEntryProjection | null {
    for (let index = messages.length - 1; index >= 0; index -= 1) {
        if (messages[index].role === "assistant") return messages[index];
    }
    return null;
}

function isRealUser(message: LkgEntryProjection): boolean {
    return message.role === "user" && !message.synthetic && message.id !== null;
}

function assistantIsActive(message: LkgEntryProjection): boolean {
    return message.finish === "tool-calls" || message.hasIncompleteTool;
}

export function findLkgAnchor(messages: LkgEntryProjection[]): number | null {
    const assistant = latestAssistant(messages);
    const assistantTime = assistant?.timeCreated ?? null;
    if (assistant && assistantTime === null) return null;
    let anchor = -1;
    for (let index = messages.length - 1; index >= 0; index -= 1) {
        const message = messages[index];
        if (!isRealUser(message)) continue;
        if (assistant && assistantIsActive(assistant)) {
            if (
                assistantTime === null ||
                message.timeCreated === null ||
                message.timeCreated <= assistantTime
            ) {
                continue;
            }
        }
        anchor = index;
        break;
    }
    return anchor >= 0 ? anchor : null;
}

function asEntryProjection(input: LkgEntryProjection[] | MessageLike[]): LkgEntryProjection[] {
    if (input.length === 0 || "hasIncompleteTool" in (input[0] as object)) {
        return input as LkgEntryProjection[];
    }
    return projectLkgEntry(input as MessageLike[]);
}

function outputMessageIsPostAnchor(
    message: MessageLike,
    inputIndexById: Map<string, number>,
    anchorIndex: number,
    systemIndices: Map<MessageLike, number>,
): boolean | null {
    const id = messageId(message);
    if (id !== null) {
        const inputIndex = inputIndexById.get(id);
        if (inputIndex !== undefined) return inputIndex > anchorIndex;
        if (!isSyntheticOutput(message)) return null;
        const linked = ["sourceMessageId", "ownerMessageId", "anchorMessageId", "messageId"]
            .map((key) => recordValue(messageInfo(message), key))
            .find((value) => typeof value === "string");
        if (typeof linked === "string") {
            const linkedIndex = inputIndexById.get(linked);
            if (linkedIndex === undefined) return null;
            return linkedIndex > anchorIndex;
        }
        return false;
    }
    // A covered OpenCode 2 instruction row put back by postprocess has no id but
    // always comes before every retained row, so it belongs to the saved prefix.
    if (isCoveredInstructionRow(message.info)) return false;
    if (messageRole(message) === "system") {
        const index = systemIndices.get(message);
        return index === undefined ? null : index > anchorIndex;
    }
    if (!isSyntheticOutput(message)) return null;
    const linked = ["sourceMessageId", "ownerMessageId", "anchorMessageId"]
        .map((key) => recordValue(message.info, key))
        .find((value) => typeof value === "string");
    if (typeof linked !== "string") return false;
    const linkedIndex = inputIndexById.get(linked);
    return linkedIndex === undefined ? null : linkedIndex > anchorIndex;
}

/**
 * The last input row in front of the first row the request still carries, or
 * -1 when it carries none. Summaries in the history head stand for those rows,
 * and in a long turn they can reach past the newest user message. The saved
 * prefix has to end after them: a replay appends every input row behind its
 * end, so a prefix ending at the user message would send the summarized rows
 * again. Restored instruction rows have no id and do not count as carried.
 */
function lastCoveredInputIndex(
    output: MessageLike[],
    inputIndexById: ReadonlyMap<string, number>,
): number {
    let firstKept = Number.POSITIVE_INFINITY;
    for (const message of output) {
        const id = messageId(message);
        const index = id === null ? undefined : inputIndexById.get(id);
        if (index !== undefined) firstKept = Math.min(firstKept, index);
    }
    return Number.isFinite(firstKept) ? firstKept - 1 : -1;
}

function canCountWithoutToJSON(value: object): boolean {
    try {
        return !("toJSON" in value);
    } catch {
        return false;
    }
}

/**
 * Build the replay prefix and serialize it once. The returned `jsonPrefix` is
 * the exact artifact stored in the last-known-good replay entry; callers must
 * use it as-is rather than serialize the prefix again. It holds the served
 * messages as the provider receives them: tool-state fields no host sends are
 * left out.
 */
export function buildLkgPrefix(
    input: LkgEntryProjection[] | MessageLike[],
    output: MessageLike[],
    completeOutput: LkgCaptureInput["completeOutput"] = false,
): {
    anchorIndex: number;
    anchorMessageId: string;
    inputIdSeq: string[];
    inputContentDigests: string[];
    jsonPrefix: string;
    prefixCount: number | undefined;
    /** For a `changeable` copy, the input row it must keep at least. */
    replayFloor?: number;
} | null {
    const projected = asEntryProjection(input);
    let whole = completeOutput === true;
    let replayFloor: number | undefined;
    let anchorIndex =
        whole && projected.length > 0 ? projected.length - 1 : findLkgAnchor(projected);
    if (anchorIndex === null) return null;
    const ids = projected.map((message, index) =>
        lkgInputIdentity(message.id, message.role, index),
    );
    if (ids.some((id) => id === null)) return null;
    const validIds = ids as string[];
    if (new Set(validIds).size !== validIds.length) return null;
    const inputIndexById = new Map(validIds.map((id, index) => [id, index]));
    const systemIndices = new Map<MessageLike, number>();
    if (!whole) {
        anchorIndex = Math.max(anchorIndex, lastCoveredInputIndex(output, inputIndexById));
        const inputSystems = projected.flatMap((message, index) =>
            message.id === null && message.role === "system" && !isCoveredInstructionRow(message)
                ? [{ message, index }]
                : [],
        );
        const outputSystems = output.filter(
            (message) => messageId(message) === null && messageRole(message) === "system",
        );
        // Require the ordinary instruction sequence, including post-anchor rows:
        // a missing duplicate must not move another occurrence across the seam.
        // Covered input rows are already digest-bound; legacy sessions can omit
        // them. If served, they precede the ordinary sequence. Trimming can also
        // newly mark an ordinary input row as covered without changing its bytes.
        const restoredCount = outputSystems.length - inputSystems.length;
        if (
            restoredCount < 0 ||
            outputSystems
                .slice(0, restoredCount)
                .some((message) => !isCoveredInstructionRow(message.info))
        )
            return null;
        let retirementAnchor = anchorIndex;
        let retirementExtensionValid = true;
        for (let index = 0; index < inputSystems.length; index += 1) {
            const source = inputSystems[index];
            const message = outputSystems[index + restoredCount];
            const digest = source.message.contentDigest?.();
            const servedDigest = lkgContentDigest(message);
            const sourceID = hostInstructionRowID(source.message);
            const expectedDigest = isRetiredInstructionRow(message.info)
                ? sourceID && hostInstructionRowID(message.info) === sourceID
                    ? source.message.retiredContentDigest?.()
                    : undefined
                : digest;
            if (!digest) return null;
            const legacyHostReplay =
                message.info.hostSystemLegacyShape === true &&
                message.info.hostSystemID !== undefined &&
                message.info.hostSystemID === source.message.hostSystemID;
            if (!legacyHostReplay && (!expectedDigest || servedDigest !== expectedDigest)) {
                if (!isRetiredInstructionRow(message.info) || source.index <= anchorIndex)
                    return null;
                // An unproven retired shape may stay outside the saved prefix.
                // Keep the ordinary anchor and replay its pristine tail instead.
                retirementExtensionValid = false;
            } else if (isRetiredInstructionRow(message.info)) {
                retirementAnchor = Math.max(retirementAnchor, source.index);
            }
            if (isCoveredInstructionRow(message.info) && source.index > anchorIndex) return null;
            systemIndices.set(message, source.index);
        }
        // Include validated retirements after the ordinary anchor; otherwise a
        // saved-prefix replay would restore those retired system rows from its pristine tail.
        if (retirementExtensionValid) anchorIndex = retirementAnchor;
        if (retirementExtensionValid && completeOutput) {
            whole = true;
            replayFloor = anchorIndex;
            anchorIndex = projected.length - 1;
        }
    }
    const anchorMessageId = validIds[anchorIndex];
    const inputContentDigests = projected
        .slice(0, anchorIndex + 1)
        .map((message) => message.contentDigest?.() ?? null);
    if (inputContentDigests.some((digest) => digest === null)) return null;
    const prefix: MessageLike[] = [];
    let canCountFromArray = canCountWithoutToJSON(prefix);
    for (const message of output) {
        const postAnchor = whole
            ? false
            : outputMessageIsPostAnchor(message, inputIndexById, anchorIndex, systemIndices);
        if (postAnchor === null) return null;
        // The payload bridge omits durable empty instruction rows. Their raw
        // coordinates still bind the prefix, but an empty system message is not
        // part of the request the provider received.
        if (
            isRetiredInstructionRow(message.info) &&
            messageRole(message) === "system" &&
            messageParts(message).length === 0
        )
            continue;
        // Store only what the provider receives (see provider-visible-parts.ts).
        // The hosts build the request from the replayed array through conversions
        // that read none of the removed tool-state fields, so a replay sends the
        // same request; tool metadata such as workspace diagnostics made the
        // snapshot hundreds of MiB, too large to keep, and serializing it cost
        // every pass.
        if (!postAnchor) {
            const visible = providerVisibleMessage(message);
            canCountFromArray &&= canCountWithoutToJSON(visible);
            prefix.push(visible);
        }
    }
    canCountFromArray &&= canCountWithoutToJSON(prefix);
    let jsonPrefix: string;
    try {
        jsonPrefix = knownTextJsonPieces(prefix)?.join("") ?? JSON.stringify(prefix);
        if (typeof jsonPrefix !== "string") return null;
    } catch {
        return null;
    }
    // Code can add a root hook after the first check. The hook can remove itself before this check.
    // The array count is a fast path. The parsed JSON gives the correct count.
    canCountFromArray &&= canCountWithoutToJSON(prefix);
    return {
        anchorIndex,
        anchorMessageId,
        inputIdSeq: validIds.slice(0, anchorIndex + 1),
        inputContentDigests: inputContentDigests as string[],
        jsonPrefix,
        prefixCount: canCountFromArray ? prefix.length : undefined,
        replayFloor,
    };
}

export function captureLkgSlot(args: LkgCaptureInput): boolean {
    const built = buildLkgPrefix(args.input, args.output, args.completeOutput);
    if (!built) return false;
    const modelKeys = canonicalLkgModelKeys(args.modelKey, args.providerKey);
    const slot: LkgSlot = {
        jsonPrefix: built.jsonPrefix,
        inputIdSeq: built.inputIdSeq,
        inputContentDigests: built.inputContentDigests,
        lastInputMessageId: built.anchorMessageId,
        modelKey: modelKeys.modelKey,
        providerKey: modelKeys.providerKey,
        capturedAt: args.capturedAt ?? Date.now(),
    };
    const captured = captureSlot(args.sessionId, slot);
    if (captured) lkgReplayFloors.set(args.sessionId, [slot.capturedAt, built.replayFloor]);
    if (captured)
        noteCapturedLkgRequest({
            sessionId: args.sessionId,
            slot,
            prefixCount: built.prefixCount,
            // In TypeScript mode the saved last-known-good copy can stop before the
            // tool calls still running at the end of the request. Such a partial copy
            // is not what the provider measured, so it gets no usage identity.
            request:
                built.anchorIndex === args.input.length - 1
                    ? claimLkgRequestIdentity(args.sessionId)
                    : undefined,
            systemPromptTokens: args.systemPromptTokens ?? 0,
            agentName: args.agentName,
        });
    return captured;
}

function entryIdsAreValid(slot: LkgSlot, entryIds: string[]): boolean {
    if (slot.inputIdSeq.length === 0 || entryIds.length < slot.inputIdSeq.length) return false;
    if (slot.inputIdSeq[slot.inputIdSeq.length - 1] !== slot.lastInputMessageId) return false;
    const seen = new Set<string>();
    for (const id of entryIds) {
        if (!id || seen.has(id)) return false;
        seen.add(id);
    }
    if (entryIds.indexOf(slot.lastInputMessageId) !== slot.inputIdSeq.length - 1) return false;
    for (let index = 0; index < slot.inputIdSeq.length; index += 1) {
        if (entryIds[index] !== slot.inputIdSeq[index]) return false;
    }
    return true;
}

/**
 * Every captured message is unchanged. A digest in the legacy format (a slot
 * written before the current format) is compared with the entry's legacy
 * digest of the same message; with none to compare, it does not match.
 */
function entryContentIsValid(slot: LkgSlot, entry: LkgEntryNote): boolean {
    const { entryContentDigests, entryLegacyContentDigests } = entry;
    const unchanged = unchangedLkgInputRows(slot, entryContentDigests, entryLegacyContentDigests);
    return unchanged === slot.inputContentDigests.length;
}

/** The saved copy cut behind input row `last`. */
function shortenedSlot(slot: LkgSlot, last: number): LkgSlot {
    const prefix = JSON.parse(slot.jsonPrefix) as MessageLike[];
    const laterRow = (message: MessageLike) =>
        slot.inputIdSeq.indexOf(messageId(message) ?? "", last + 1);
    const cut = prefix.findIndex((message) => laterRow(message) >= 0);
    // Instruction rows have no id in the request, so the ones between the cut
    // and the next row with an id are counted off.
    const instructions = slot.inputIdSeq
        .slice(last + 1, cut < 0 ? undefined : laterRow(prefix[cut]))
        .filter((id) => id.startsWith(POSITIONAL_SYSTEM_KEY)).length;
    return {
        ...slot,
        jsonPrefix: JSON.stringify(prefix.slice(0, (cut < 0 ? prefix.length : cut) - instructions)),
        inputIdSeq: slot.inputIdSeq.slice(0, last + 1),
        inputContentDigests: slot.inputContentDigests.slice(0, last + 1),
        lastInputMessageId: slot.inputIdSeq[last],
    };
}

function partCallIds(message: MessageLike): string[] {
    const ids: string[] = [];
    for (const rawPart of messageParts(message)) {
        if (!rawPart || typeof rawPart !== "object") continue;
        const part = rawPart as Record<string, unknown>;
        if (part.type !== "tool" && part.type !== "tool_use") continue;
        const callId = part.callID ?? part.callId ?? part.id;
        if (typeof callId === "string" && callId.length > 0) ids.push(callId);
    }
    return ids;
}

function partResultIds(message: MessageLike): string[] {
    const ids: string[] = [];
    for (const rawPart of messageParts(message)) {
        if (!rawPart || typeof rawPart !== "object") continue;
        const part = rawPart as Record<string, unknown>;
        if (part.type !== "tool_result" && part.type !== "tool-result") continue;
        const callId = part.tool_call_id ?? part.tool_use_id ?? part.callID ?? part.callId;
        if (typeof callId === "string" && callId.length > 0) ids.push(callId);
    }
    return ids;
}

function partIsReasoning(part: unknown): boolean {
    return Boolean(
        part && typeof part === "object" && (part as Record<string, unknown>).type === "reasoning",
    );
}

function partIsAnthropicThinking(part: unknown): boolean {
    if (!part || typeof part !== "object") return false;
    const type = (part as Record<string, unknown>).type;
    return type === "thinking" || type === "reasoning" || type === "redacted_thinking";
}

function partEndsAnthropicAssistantRun(part: unknown): boolean {
    if (!part || typeof part !== "object") return false;
    const value = part as Record<string, unknown>;
    return (
        value.type === "tool" && value.providerExecuted !== true && toolCallHasEnded(value.state)
    );
}

function partIsOpenCodeStepMetadata(part: unknown): boolean {
    if (!part || typeof part !== "object") return false;
    const type = (part as Record<string, unknown>).type;
    return type === "step-start" || type === "step-finish";
}

/**
 * The Anthropic adapter merges adjacent assistant content before sending it. A
 * completed non-provider-executed tool result materializes as user content and
 * starts a new assistant run, while OpenCode's step markers do not materialize
 * on the provider wire.
 * Leading signed thinking blocks are safe together only when they originate in
 * the same assistant message. Thinking after content or from a later merged
 * assistant message is declined rather than rewriting its signature.
 */
export function validateAnthropicReasoningRuns(messages: MessageLike[]): boolean {
    let index = 0;
    while (index < messages.length) {
        if (messageRole(messages[index]) !== "assistant") {
            index += 1;
            continue;
        }
        // The run's first message is the first one that contributes provider content;
        // an assistant holding only step markers does not reach the wire, so it cannot
        // make a later message's leading thinking count as merged.
        let firstMessageInRun: number | null = null;
        let sawOtherContent = false;
        while (index < messages.length && messageRole(messages[index]) === "assistant") {
            for (const part of messageParts(messages[index])) {
                if (partEndsAnthropicAssistantRun(part)) {
                    firstMessageInRun = null;
                    sawOtherContent = false;
                } else if (!partIsOpenCodeStepMetadata(part)) {
                    if (firstMessageInRun === null) firstMessageInRun = index;
                    if (partIsAnthropicThinking(part)) {
                        if (sawOtherContent || index !== firstMessageInRun) return false;
                    } else {
                        sawOtherContent = true;
                    }
                }
            }
            index += 1;
        }
    }
    return true;
}

export function validateLkgSeamBoundary(prefix: MessageLike[], tail: MessageLike[]): boolean {
    const last = prefix[prefix.length - 1];
    const first = tail[0];
    if (!last || !first) return true;
    const lastCalls = partCallIds(last);
    if (lastCalls.length === 0) return true;
    const firstCalls = new Set([...partCallIds(first), ...partResultIds(first)]);
    if (messageRole(first) === "tool" || lastCalls.some((callId) => firstCalls.has(callId)))
        return false;
    return !messageParts(last).some((part) => {
        if (!part || typeof part !== "object") return false;
        const value = part as Record<string, unknown>;
        return value.type === "tool" && !toolCallHasEnded(value.state);
    });
}

export function validateLkgSeam(
    prefix: MessageLike[],
    tail: MessageLike[],
    providerKey: string | null,
): boolean {
    const all = [...prefix, ...tail];
    const ids = new Set<string>();
    const calls = new Set<string>();
    const results = new Set<string>();
    for (const message of all) {
        const id = messageId(message);
        if (id !== null) {
            if (ids.has(id)) return false;
            ids.add(id);
        }
        for (const callId of partCallIds(message)) {
            if (calls.has(callId)) return false;
            calls.add(callId);
        }
        for (const callId of partResultIds(message)) {
            if (results.has(callId)) return false;
            results.add(callId);
        }
        if (messageRole(message) !== "assistant" && messageParts(message).some(partIsReasoning))
            return false;
        if (
            providerKey !== "anthropic" &&
            messageParts(message).some((part) => {
                if (!part || typeof part !== "object") return false;
                const value = part as Record<string, unknown>;
                return (value.type === "text" || value.type === "reasoning") && value.text === "";
            })
        )
            return false;
    }
    if (!validateLkgSeamBoundary(prefix, tail)) return false;
    const wireCandidates = all.map((message) => message as unknown as { role: string });
    if (wireCandidates.every((message) => typeof message.role === "string")) {
        const adjacency = assertOpenAiCompatAdjacency(wireCandidates);
        if (!adjacency.ok) return false;
        const wireCallIds = new Set<string>();
        for (const wireMessage of wireCandidates) {
            for (const call of (wireMessage as { tool_calls?: Array<{ id: string }> }).tool_calls ??
                []) {
                if (wireCallIds.has(call.id)) return false;
                wireCallIds.add(call.id);
            }
        }
    }
    return true;
}

type LkgReplayStage = "savedRequestLoad" | "identityCheck" | "replayRebuild";

function observeReplayStage(
    onStage: ((stage: LkgReplayStage) => void) | undefined,
    stage: LkgReplayStage,
) {
    try {
        onStage?.(stage);
    } catch {
        // Observation cannot change whether a saved request is safe to replay.
    }
}

export function replayLkg(args: {
    sessionId: string;
    messages: MessageLike[];
    modelKey: string | null;
    providerKey: string | null;
    entry?: LkgEntryNote | null;
    skipSeamValidation?: boolean;
    /** Reapply persisted thinking-strip decisions before validating the candidate's wire shape. */
    prepareReplay?: (messages: MessageLike[]) => void;
    onStage?: (stage: LkgReplayStage) => void;
}): { ok: true; messages: MessageLike[] } | { ok: false; reason: LkgValidationFailure } {
    if (args.onStage) observeReplayStage(args.onStage, "savedRequestLoad");
    let slot = getSlot(args.sessionId);
    if (!slot) return { ok: false, reason: "lkg_invalidated_reshape" };
    if (args.onStage) observeReplayStage(args.onStage, "identityCheck");
    const requestedModelKeys = canonicalLkgModelKeys(args.modelKey, args.providerKey);
    const capturedModelKeys = canonicalLkgModelKeys(slot.modelKey, slot.providerKey);
    if (
        capturedModelKeys.modelKey !== requestedModelKeys.modelKey ||
        capturedModelKeys.providerKey !== requestedModelKeys.providerKey
    ) {
        dropSlot(args.sessionId, "lkg_model_mismatch");
        return { ok: false, reason: "lkg_model_mismatch" };
    }
    const entry = args.entry ?? noteEntry(args.sessionId, args.messages);
    if (entry?.shortened) slot = shortenedSlot(slot, entry.anchorIndex);
    if (
        !entry ||
        entry.anchorIndex !== slot.inputIdSeq.length - 1 ||
        !entryIdsAreValid(slot, entry.entryInputIds)
    ) {
        dropSlot(args.sessionId, "lkg_invalidated_reshape");
        return { ok: false, reason: "lkg_invalidated_reshape" };
    }
    if (!entryContentIsValid(slot, entry)) {
        dropSlot(args.sessionId, "lkg_content_mismatch");
        return { ok: false, reason: "lkg_content_mismatch" };
    }
    if (args.onStage) observeReplayStage(args.onStage, "replayRebuild");
    let prefix: MessageLike[];
    try {
        const parsed = JSON.parse(slot.jsonPrefix) as unknown;
        if (!Array.isArray(parsed)) throw new Error("prefix is not an array");
        prefix = parsed as MessageLike[];
    } catch {
        dropSlot(args.sessionId, "lkg_seam_invalid");
        return { ok: false, reason: "lkg_seam_invalid" };
    }
    const replayed = [...prefix, ...entry.pristineTail];
    args.prepareReplay?.(replayed);
    if (!args.skipSeamValidation) {
        if (!validateLkgSeamBoundary(prefix, entry.pristineTail)) {
            dropSlot(args.sessionId, "lkg_unsafe_seam");
            return { ok: false, reason: "lkg_unsafe_seam" };
        }
        if (!validateLkgSeam(prefix, entry.pristineTail, requestedModelKeys.providerKey)) {
            dropSlot(args.sessionId, "lkg_seam_invalid");
            return { ok: false, reason: "lkg_seam_invalid" };
        }
    }
    if (
        requestedModelKeys.providerKey === "anthropic" &&
        !validateAnthropicReasoningRuns(replayed)
    ) {
        dropSlot(args.sessionId, "lkg_anthropic_reasoning_run_invalid");
        return { ok: false, reason: "lkg_anthropic_reasoning_run_invalid" };
    }
    return { ok: true, messages: replayed };
}

function messageIdOf(message: unknown): string | undefined {
    if (typeof message !== "object" || message === null) return undefined;
    const info = (message as { info?: unknown }).info;
    if (typeof info !== "object" || info === null) return undefined;
    const id = (info as { id?: unknown }).id;
    return typeof id === "string" ? id : undefined;
}

/**
 * Where a previous process served raw messages from a frozen replay, or null when
 * it did not: `index` is the first snapshot message the module now renders
 * differently, and `rawRunStart` is the raw-input index where the snapshot's
 * trailing raw run begins (the first message the freeze served raw).
 *
 * A frozen replay serves the snapshot's prefix followed by the raw input's newer
 * messages, and a frozen healthy pass captures exactly that. So after a restart, a
 * snapshot the freeze captured ends in a run of messages exactly as the host sent
 * them, and inside that run the module now renders at least one message
 * differently. Only that trailing run is searched.
 *
 * A healthy snapshot holds module output. For each message either the module
 * renders it like the raw input (module equals raw) or it does not (snapshot
 * differs from raw); host additions such as nudges also make the snapshot differ
 * from raw. A healthy snapshot that is only stale (for example a database restored
 * from an older backup) can hold a message the module has since re-rendered, but
 * module output that differs from raw (tagged user turns) normally follows it, so
 * it does not sit inside an all-raw trailing run. Requiring the run to reach the
 * snapshot's end is what keeps such a snapshot from resuming a freeze.
 *
 * `key` must compare messages as the provider would see them; it must apply the
 * session's persisted thinking strips to all three arrays alike, so a stripped
 * block in the snapshot does not read as a difference.
 */
export function coldStartRawServedIndex(args: {
    slotMessages: readonly unknown[];
    rawInput: readonly unknown[];
    moduleOutput: readonly unknown[];
    key: (message: unknown) => string;
}): { index: number; rawRunStart: number } | null {
    const raw = messagesById(args.rawInput);
    const rendered = messagesById(args.moduleOutput);
    // Walk back from the end over messages the snapshot holds exactly as the host
    // sent them; `runStart` is where that trailing raw run begins.
    const rawKeys: string[] = [];
    let runStart = args.slotMessages.length;
    while (runStart > 0) {
        const served = args.slotMessages[runStart - 1];
        const id = messageIdOf(served);
        const rawMessage = id === undefined ? undefined : raw.get(id);
        if (rawMessage === undefined) break;
        const rawKey = args.key(rawMessage);
        if (args.key(served) !== rawKey) break;
        runStart -= 1;
        rawKeys[runStart] = rawKey;
    }
    for (let index = runStart; index < args.slotMessages.length; index += 1) {
        const id = messageIdOf(args.slotMessages[index]) as string;
        const moduleMessage = rendered.get(id);
        if (moduleMessage !== undefined && args.key(moduleMessage) !== rawKeys[index]) {
            const runStartId = messageIdOf(args.slotMessages[runStart]) as string;
            const rawRunStart = args.rawInput.findIndex(
                (message) => messageIdOf(message) === runStartId,
            );
            return { index, rawRunStart };
        }
    }
    return null;
}

function messagesById(messages: readonly unknown[]): Map<string, unknown> {
    const map = new Map<string, unknown>();
    for (const message of messages) {
        const id = messageIdOf(message);
        if (id !== undefined) map.set(id, message);
    }
    return map;
}

/**
 * The array a previous process most likely served last when it ended right after
 * a last-known-good replay it never captured, or null when the input shows no
 * such replay.
 *
 * A failure, parked or wrapper replay serves the snapshot followed by the raw
 * input's newer messages and captures nothing, so after a restart the snapshot
 * ends before messages the provider saw raw. A healthy pass captures through the
 * newest real user message every time, so in a healthy session the only real user
 * message after the snapshot's end is the newest input message. A real user
 * message after the snapshot's end with more messages after it, which the module
 * now renders differently from the raw input, therefore shows an uncaptured pass
 * that served it raw (or, rarely, a healthy pass whose capture was lost), and the
 * thinking produced after it is bound to the raw bytes.
 *
 * Returns the snapshot followed by the raw input after the snapshot's last
 * message, which is what such a replay served. `key` compares messages as the
 * provider sees them, with the session's persisted thinking strips applied.
 */
export function coldStartUncapturedReplay(args: {
    slotMessages: readonly unknown[];
    rawInput: readonly unknown[];
    moduleOutput: readonly unknown[];
    key: (message: unknown) => string;
}): { lastServed: unknown[]; rawUserIndex: number } | null {
    const lastSlotId = messageIdOf(args.slotMessages.at(-1));
    if (lastSlotId === undefined) return null;
    const slotEnd = args.rawInput.findIndex((message) => messageIdOf(message) === lastSlotId);
    if (slotEnd < 0) return null;
    const rendered = messagesById(args.moduleOutput);
    // The newest input message is excluded: nothing has been produced against it.
    for (let index = slotEnd + 1; index < args.rawInput.length - 1; index += 1) {
        const rawMessage = args.rawInput[index];
        const info = (rawMessage as { info?: { role?: unknown; synthetic?: unknown } })?.info;
        if (info?.role !== "user" || info.synthetic === true) continue;
        const id = messageIdOf(rawMessage);
        const moduleMessage = id === undefined ? undefined : rendered.get(id);
        if (moduleMessage === undefined) continue;
        if (args.key(moduleMessage) === args.key(rawMessage)) continue;
        return {
            lastServed: [...args.slotMessages, ...args.rawInput.slice(slotEnd + 1)],
            rawUserIndex: index,
        };
    }
    return null;
}

export function validateLkgEntry(slot: LkgSlot, entryIds: string[]): boolean {
    return entryIdsAreValid(slot, entryIds);
}
