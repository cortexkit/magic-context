import { markProviderRunCalls } from "../../hooks/magic-context/assistant-on-wire";
import { isDroppedToolOutput } from "../../hooks/magic-context/ctx-reduce-nudge";
import {
    instructionRowSource,
    isCoveredInstructionRow,
    markCoveredInstructionRow,
    markHostInstructionRow,
    markInstructionRowSource,
} from "../../hooks/magic-context/host-served-rows";
import { flatInlineMedia } from "../../hooks/magic-context/image-token-estimate";
import { modelAcceptsEmptyContent } from "../../hooks/magic-context/sentinel";
import { markServedShapeRepair } from "../../hooks/magic-context/served-shape-repair";
import { getEmptyImageParts } from "../../hooks/magic-context/strip-content";
import type { MessageLike } from "../../hooks/magic-context/tag-messages";
import { log, sessionLog } from "../../shared/logger";
import { isRecord } from "../../shared/record-type-guard";
import { type CutOffParts, markCutOffParts } from "../fold/cut-off-rows";
import {
    hostMakesMediaAfterContext,
    hostMediaAsset,
    hostMediaFromEncoded,
} from "../fold/host-media";
import type { SupersessionRow } from "../fold/instruction-supersession";
import { nativeRowID } from "../fold/native-replay";
import { unavailableAttachmentLog, unavailableAttachmentNote } from "../fold/restore";
import { isToolError, toolErrorText, toolStateContent } from "../tool-result";
import { stripCopiedTagNotation } from "./copied-tag-notation";
import { sessionOriginNoteOwner } from "./session-origin-note";
import type { SessionContext, V2Message } from "./types";

export const HEAD_IDS = ["__magic_context_v2_m0__", "__magic_context_v2_m1__"] as const;
type Part = Record<string, unknown>;
const HOST_CONTENT_TYPES = new Set([
    "text",
    "media",
    "tool-call",
    "tool-result",
    "reasoning",
    "compaction",
    "effort",
    "tools",
]);

// Logged to the plugin's own log, never the host's stderr: this runs inside the host's
// per-turn context hook.
function rejectContentPart(message: MessageLike, part: Part, reason: string): void {
    const type = typeof part.type === "string" ? part.type : "<missing>";
    const text = `v2 context omitted a content part the host would reject: type=${type} message=${String(message.info.id ?? "<head>")} reason=${reason}`;
    if (typeof message.info.sessionID === "string") sessionLog(message.info.sessionID, text);
    else log(text);
}

/** Session, message and part positions whose media repair has been logged. */
const mediaRepairLogged = new Set<string>();

/** Resolve stored bytes only after image stripping, sizing and replay capture. */
export function finishRestoredMedia(draft: SessionContext, hostVersion: string | undefined): void {
    let canMakeMedia: boolean | undefined;
    let messages: V2Message[] | undefined;
    for (const [index, message] of draft.messages.entries()) {
        if (!message.content.some(flatInlineMedia)) continue;
        const mayUseDataURL =
            (message.role === "user" || message.role === "assistant") &&
            (message.metadata === undefined || isRecord(message.metadata)) &&
            (canMakeMedia ??= hostMakesMediaAfterContext(hostVersion));
        let needsMetadata = false;
        const content = message.content.map((part, partIndex) => {
            const inline = flatInlineMedia(part);
            if (!inline) return part;
            const {
                data: _data,
                mediaType: _mime,
                restoredAttachment: _restored,
                type: _type,
                ...rest
            } = part;
            const { data, mediaType } = inline;
            const asset = hostMediaAsset(data, mediaType);
            if (typeof asset !== "string") return { type: "media", media: asset, ...rest };
            if (mayUseDataURL) {
                needsMetadata = true;
                return { type: "media", media: `data:${mediaType};base64,${data}`, ...rest };
            }
            const name = typeof part.filename === "string" ? part.filename : undefined;
            const rowID = message.id ?? "<unknown>";
            const key = JSON.stringify([draft.sessionID, rowID, partIndex]);
            if (!mediaRepairLogged.has(key)) {
                mediaRepairLogged.add(key);
                sessionLog(
                    draft.sessionID,
                    unavailableAttachmentLog({ rowID, name, mediaType, reason: asset }),
                );
            }
            return { type: "text", text: unavailableAttachmentNote(name, mediaType) };
        });
        messages ??= draft.messages.slice();
        messages[index] = {
            ...message,
            content,
            ...(needsMetadata && message.metadata === undefined ? { metadata: {} } : {}),
        };
    }
    if (messages) draft.messages = messages;
}

/**
 * The note sent in place of a media part for which no host asset can be built. The part
 * may come from the current turn as well as from restored history, so the wording says
 * only that the attachment could not be passed on. It depends only on the part, so every
 * request that still carries such a part gets the same bytes and the prompt cache keeps
 * the corrected prefix.
 */
export function unpassableAttachmentNote(name: string | undefined, mediaType: string): string {
    return `[Attachment ${name ? `"${name}" ` : ""}(${mediaType}) could not be passed to the model]`;
}

/**
 * A media part holding no host asset instance, made acceptable to the host. Rebuilt in the
 * host's own asset class when possible: the JSON form of an asset (`{ source, ... }`, what
 * `Media.Asset.toJSON` emits, for example after the Rust module echoes a message) through
 * the host's codec, or the flat `{ mediaType, data }` shape an older build's restore
 * produced. Only when no asset can be built does it become a note. Logged once per part.
 */
function repairMediaPart(
    message: MessageLike,
    partIndex: number,
    part: Part,
    logRepair: boolean,
): Part {
    const media = isRecord(part.media) ? part.media : undefined;
    const source = isRecord(media?.source) ? media.source : undefined;
    const mediaType = [part.mediaType, media?.mediaType, source?.mediaType].find(
        (value): value is string => typeof value === "string",
    );
    let asset: object | string = "the part has neither an encoded asset nor inline data";
    if (media && source) asset = hostMediaFromEncoded(media);
    else if (part.media === undefined && typeof part.data === "string" && mediaType)
        asset = hostMediaAsset(part.data, mediaType);
    const sessionID = typeof message.info.sessionID === "string" ? message.info.sessionID : "";
    const key = JSON.stringify([sessionID, message.info.id ?? null, partIndex]);
    if (logRepair && !mediaRepairLogged.has(key)) {
        mediaRepairLogged.add(key);
        const where = `message=${String(message.info.id ?? "<head>")} part=${partIndex} mediaType=${mediaType ?? "unknown"} fields=${Object.keys(part).join(",")}`;
        const text =
            typeof asset === "string"
                ? `v2 context replaced a media part that has no host asset by a note: ${where} reason=${JSON.stringify(asset)}`
                : `v2 context rebuilt a media part that had no host asset instance: ${where}`;
        if (sessionID) sessionLog(sessionID, text);
        else log(text);
    }
    if (typeof asset !== "string") {
        // The JSON form keeps every key in place; only `media` gets the host's instance.
        if (media) return { ...part, media: asset };
        // The flat shape gets the key order of the host's own rendering of an attachment:
        // type, media, then the part's other keys (filename, metadata).
        const { type: _type, mediaType: _mediaType, data: _data, ...rest } = part;
        return { type: "media", media: asset, ...rest };
    }
    const name = typeof part.filename === "string" ? part.filename : undefined;
    return {
        type: "text",
        text: unpassableAttachmentNote(name, mediaType ?? "unknown media type"),
        ...(part.cache === undefined ? {} : { cache: part.cache }),
    };
}

/** Sessions whose empty-text omission has been logged in this process. */
const emptyTextOmissionLogged = new Set<string>();

/**
 * Put a cache hint taken from a removed part back on `content` where OpenCode
 * 2's own cache policy marks a message: its last text part, or its last part
 * when it has no text. A message that already carries a hint keeps it alone,
 * so a removal never adds a breakpoint the host would not have had.
 */
function placeCacheHint(content: Part[], hint: unknown): void {
    if (content.length === 0 || content.some((part) => part.cache !== undefined)) return;
    let lastText = content.length - 1;
    while (lastText >= 0 && content[lastText]?.type !== "text") lastText -= 1;
    const index = lastText >= 0 ? lastText : content.length - 1;
    content[index] = { ...content[index], cache: hint };
}

/**
 * Take eligible empty text parts out of `content` and return how many were
 * removed. For provider `anthropic`, remove all empty text parts; otherwise,
 * remove only image replacements whose saved marker is empty. Anthropic
 * rejects an empty text block with HTTP 400, and OpenCode 2 forwards one in a
 * `system` row as is (see `wholeMessageNeutralizationRemoves` in
 * hooks/magic-context/sentinel.ts, which keeps the pipeline from producing
 * one). In user and assistant rows the host drops empty text itself, so
 * taking it out here sends the same request. A cache hint on a removed part
 * moves to this message, or to the previous rendered message when nothing is
 * left here (`placeCacheHint`).
 */
function removeEmptyTextParts(
    content: Part[],
    rendered: V2Message[],
    mayRemove: (part: Part) => boolean,
): number {
    let hint: unknown;
    let removed = 0;
    for (let index = content.length - 1; index >= 0; index -= 1) {
        const part = content[index];
        if (part?.type !== "text" || part.text !== "" || !mayRemove(part)) continue;
        if (hint === undefined) hint = part.cache;
        content.splice(index, 1);
        removed += 1;
    }
    if (hint !== undefined) {
        const target = content.length > 0 ? content : rendered.at(-1)?.content;
        if (target) placeCacheHint(target, hint);
    }
    return removed;
}

interface ToolBridge {
    call?: Part;
    result?: Part;
    native?: Part;
    output: string;
    resultMessage?: V2Message;
    /** The host result's `content` value when it carries files (see fileContentValue). */
    files?: Part[];
}

/** True for an object structuredClone would flatten: anything other than a plain object or
 * array. OpenCode 2.0.15 puts an attachment's bytes in a `Media.Asset` class instance, and
 * the host's schema accepts only a real instance when it rebuilds the draft after the hook. */
function isHostInstance(value: unknown): value is object {
    if (!value || typeof value !== "object" || Array.isArray(value)) return false;
    const prototype = Object.getPrototypeOf(value);
    return prototype !== Object.prototype && prototype !== null;
}

export function containsHostInstance(value: unknown): boolean {
    if (isHostInstance(value)) return true;
    if (Array.isArray(value)) return value.some(containsHostInstance);
    if (value && typeof value === "object") return Object.values(value).some(containsHostInstance);
    return false;
}

/** Deep copy that keeps class instances by reference, so a pipeline edit to the copy cannot
 * reach the host's draft while the host's own objects survive the round trip. */
export function clonePreservingInstances<T>(value: T): T {
    return cloneCounting(value, undefined);
}

/** {@link clonePreservingInstances} that also estimates the heap the copy keeps alive, in
 * the same walk. Strings are charged at two bytes per UTF-16 code unit, as the other
 * process-local caches charge them; arrays and objects get a base allowance plus one per
 * element or property; class instances kept by reference are charged for the data they
 * reach. An estimate for cache budgets, not an exact heap measurement. */
export function clonePreservingInstancesMeasured<T>(value: T): { copy: T; bytes: number } {
    const meter = { bytes: 0 };
    const copy = cloneCounting(value, meter);
    return { copy, bytes: meter.bytes };
}

function cloneCounting<T>(value: T, meter: { bytes: number } | undefined): T {
    if (isHostInstance(value)) {
        if (meter) meter.bytes += instanceBytes(value, new WeakSet());
        return value;
    }
    if (Array.isArray(value)) {
        if (meter) meter.bytes += 16 + 8 * value.length;
        return value.map((entry) => cloneCounting(entry, meter)) as T;
    }
    if (value && typeof value === "object") {
        const copy: Part = {};
        if (meter) meter.bytes += 32;
        for (const [key, entry] of Object.entries(value)) {
            if (meter) meter.bytes += 16;
            copy[key] = cloneCounting(entry, meter);
        }
        return copy as T;
    }
    if (meter) meter.bytes += typeof value === "string" ? 2 * value.length : 8;
    return value;
}

/** Estimated bytes a shared class instance reaches: binary buffers at their byte length,
 * strings and other values as in {@link clonePreservingInstancesMeasured}, plus object and
 * field allowances. Each object is charged once. */
function instanceBytes(value: unknown, seen: WeakSet<object>): number {
    if (typeof value === "string") return 2 * value.length;
    if (!value || typeof value !== "object") return 8;
    if (seen.has(value)) return 0;
    seen.add(value);
    if (ArrayBuffer.isView(value)) return value.byteLength;
    if (value instanceof ArrayBuffer) return value.byteLength;
    let bytes = 32;
    for (const entry of Object.values(value)) bytes += 16 + instanceBytes(entry, seen);
    return bytes;
}

/** Content key that ignores prototypes and toJSON, so a part and its structuredClone agree. */
function contentKey(value: unknown): string {
    const plain = (entry: unknown): unknown => {
        if (ArrayBuffer.isView(entry)) {
            return {
                bytes: Buffer.from(entry.buffer, entry.byteOffset, entry.byteLength).toString(
                    "base64",
                ),
            };
        }
        if (Array.isArray(entry)) return entry.map(plain);
        if (entry && typeof entry === "object") {
            return Object.fromEntries(
                Object.entries(entry).map(([key, nested]) => [key, plain(nested)]),
            );
        }
        return entry;
    };
    return JSON.stringify(plain(value));
}

/**
 * The `content` value of a host tool result that carries files, or undefined. OpenCode 2's
 * `read` tool returns an image as `{ type: "content", value: [{ type: "text" }, { type:
 * "file", uri, mime }] }`, and the host turns each file entry into a provider image block.
 * The TS pipeline only understands a tool's `output` string, so a result like this is
 * projected as its text plus OpenCode 1-shaped `attachments`, never as serialized JSON:
 * JSON would put the base64 payload into the model's context as text.
 */
function fileContentValue(result: Part | undefined): Part[] | undefined {
    const value = result?.value;
    if (result?.type !== "content" || !Array.isArray(value)) return undefined;
    return value.some((item) => (item as Part | undefined)?.type === "file")
        ? (value as Part[])
        : undefined;
}

function contentValueText(value: Part[]): string {
    return value
        .filter((item) => item?.type === "text" && typeof item.text === "string")
        .map((item) => item.text as string)
        .join("\n");
}

/** File entries in the shape an OpenCode 1 tool part keeps in `state.attachments`, which is
 * what the token estimates read. The host's own entries are never replaced by these. */
function contentValueAttachments(value: Part[]): Part[] {
    return value
        .filter((item) => item?.type === "file")
        .map((item) => ({
            type: "file",
            mime: item.mime,
            url: item.uri,
            ...(typeof item.name === "string" ? { filename: item.name } : {}),
        }));
}

/** Project rendered messages for sizing without applying input-only edits such as tag stripping. */
export function projectRequestSizingMessages(
    draft: SessionContext,
    messages: V2Message[],
): MessageLike[] {
    return messages.map((message) => ({
        info: {
            id: message.role === "system" ? undefined : message.id,
            role: message.role,
            sessionID: draft.sessionID,
        },
        parts: message.content.map((part) => {
            if (part.type !== "tool-result" || !isRecord(part.result)) return part;
            const result = part.result;
            const items =
                result.type === "content" && Array.isArray(result.value)
                    ? (result.value as Part[])
                    : undefined;
            const output = isToolError(part)
                ? toolErrorText(result)
                : items
                  ? contentValueText(items)
                  : (result.value ?? "");
            return {
                type: "tool",
                state: {
                    input: "",
                    output,
                    ...(items ? { attachments: contentValueAttachments(items) } : {}),
                },
            };
        }),
    }));
}

/**
 * Rebuild a file-bearing tool result after the pipeline changed its text (a tag prefix, for
 * example). The host's file entries are kept by reference and in their original positions, so
 * the provider receives the same image blocks the host would send. All text entries become one
 * entry holding the new text, placed where the first text entry was. A dropped or truncated
 * result loses its files too: a drop exists to take the result out of the context, and an
 * image kept next to its drop placeholder would still be billed.
 */
function rebuildFileContent(value: Part[], output: string, attachments?: unknown): Part {
    if (isDroppedToolOutput(output)) return { type: "text", value: output };
    const rebuilt: Part[] = [];
    let placed = false;
    for (const item of value) {
        // Processed-image stripping removes projected attachments. Honor that
        // decision without reconstructing or changing any surviving host file.
        if (
            item?.type === "file" &&
            Array.isArray(attachments) &&
            !attachments.some(
                (attachment) => attachment?.url === item.uri && attachment?.mime === item.mime,
            )
        )
            continue;
        if (item?.type !== "text") {
            rebuilt.push(item);
            continue;
        }
        if (placed) continue;
        placed = true;
        rebuilt.push({ ...item, text: output });
    }
    if (!placed && output) rebuilt.unshift({ type: "text", text: output });
    return { type: "content", value: rebuilt };
}

/** Project the host's split call/result pair into the TS pipeline's native tool part.
 * Only native tool parts allocate tags; feeding a bare tool_result can replay an
 * existing tag but cannot create one. The inverse projection preserves host metadata.
 */
export function adaptPayload(
    draft: SessionContext,
    syntheticIDs: ReadonlySet<string> = new Set(),
    messageTimes: ReadonlyMap<string, MessageLike["info"]["time"]> = new Map(),
    /**
     * Attach the times as a non-enumerable `info.time`: readable by the saved
     * copy's anchor search, but left out of the content digests and of every
     * copy of the message, as if the message carried no time.
     */
    hiddenTimes = false,
    instructionRows: ReadonlyMap<string, SupersessionRow> = new Map(),
    /** What `takeCutOffNotes` took off the restored messages, by message id. */
    cutOffNotes: ReadonlyMap<string, NonNullable<V2Message["cutOff"]>> = new Map(),
    /** False with compaction off: replies then go back exactly as they are stored. */
    stripCopiedTags = true,
) {
    const existingHeads = new Map(
        draft.messages.filter((m) => HEAD_IDS.some((id) => m.id === id)).map((m) => [m.id, m]),
    );
    const source = draft.messages.filter((m) => !existingHeads.has(m.id));
    const results = new Map<string, Array<{ part: Part; message: V2Message }>>();
    // Host parts that hold class instances, keyed by content. Some pipeline stages swap a
    // structuredClone of a message's parts into place; commit() hands the host its original
    // object back for any such part the pipeline left unchanged.
    const hostParts = new Map<string, Part>();
    const hostPartTypes = new Set<unknown>();
    for (const message of source) {
        for (const part of message.content) {
            if (
                part.type !== "tool-call" &&
                part.type !== "tool-result" &&
                part.type !== "tool" &&
                containsHostInstance(part)
            ) {
                const key = contentKey(part);
                if (!hostParts.has(key)) hostParts.set(key, part);
                hostPartTypes.add(part.type);
            }
            if (part.type === "tool-result" && typeof part.id === "string") {
                const queue = results.get(part.id) ?? [];
                queue.push({ part, message });
                results.set(part.id, queue);
            }
        }
    }
    const paired = new Set<Part>();
    const bridges = new Map<unknown, ToolBridge>();
    const originals = new Map<MessageLike, V2Message>();
    // The pipeline does not preserve object identity: the drop and edit-marker paths swap a
    // rewritten structuredClone into `parts`, and trailing-blank normalization replaces a
    // message with a copy. commit() therefore also resolves a part's bridge by (message id,
    // callID) and a message's host original by id. Scoped per message because two turns may
    // reuse one callID; host tool-result carriers have no id, so they keep an object key.
    const bridgesByMessageID = new Map<string, Map<string, ToolBridge>>();
    const bridgesByCarrier = new Map<MessageLike, Map<string, ToolBridge>>();
    const originalsByID = new Map<string, V2Message>();
    const bridgesFor = (message: MessageLike) =>
        typeof message.info.id === "string"
            ? bridgesByMessageID.get(message.info.id)
            : bridgesByCarrier.get(message);
    const nativeTool = (
        call: Part | undefined,
        result: { part: Part; message: V2Message } | undefined,
    ): Part => {
        const hostResult = result?.part.result as Part | undefined;
        const failed = result !== undefined && isToolError(result.part);
        const value = hostResult?.value;
        const files = fileContentValue(hostResult);
        const output =
            failed && hostResult
                ? toolErrorText(hostResult)
                : files
                  ? contentValueText(files)
                  : typeof value === "string"
                    ? value
                    : value === undefined
                      ? ""
                      : JSON.stringify(value);
        const part = {
            type: "tool",
            callID: call?.id ?? result?.part.id,
            tool: call?.name ?? result?.part.name,
            state: {
                input: structuredClone(call?.input ?? {}),
                status: failed ? "error" : result ? "completed" : "running",
                ...(result ? { output } : {}),
                // OpenCode 2 omits the user's answers in state.metadata.answers from its
                // LLM context event. Mark built-in question results as answers until the
                // host forwards that metadata, so automatic reclaim cannot erase them.
                ...(result && (call?.name ?? result.part.name) === "question"
                    ? { metadata: { userAnswer: true } }
                    : {}),
                ...(files ? { attachments: contentValueAttachments(files) } : {}),
            },
        };
        bridges.set(part, {
            call,
            result: result?.part,
            resultMessage: result?.message,
            output,
            files,
        });
        if (result) paired.add(result.part);
        return part;
    };
    const convertedTool = (source: Part): Part => {
        const sourceState =
            source.state && typeof source.state === "object" ? (source.state as Part) : {};
        const output = toolStateContent(sourceState);
        const { content: _content, ...projectedState } = structuredClone(sourceState);
        const part = {
            type: "tool",
            callID: source.callID ?? source.id,
            tool: source.tool ?? source.name,
            state: { ...projectedState, output },
        };
        bridges.set(part, { native: source, output });
        return part;
    };
    // Pair calls before walking result carriers; the host omits IDs on those
    // carriers, while the assistant row ID remains the composite tag owner.
    const callParts = new Map<Part, Part>();
    for (const message of source) {
        for (const part of message.content) {
            if (part.type === "tool-call") {
                callParts.set(part, nativeTool(part, results.get(String(part.id))?.shift()));
            } else if (part.type === "tool") {
                callParts.set(part, convertedTool(part));
            }
        }
    }
    const messages: MessageLike[] = [];
    for (const [index, message] of draft.messages.entries()) {
        if (existingHeads.has(message.id)) continue;
        // A system row ID belongs to OpenCode's request, not the numbered transcript.
        // Keep it separately so a cloned last-good request gives the host its ID back.
        const id = message.role === "system" ? undefined : message.id;
        const noteOwner = sessionOriginNoteOwner(message, draft.messages[index + 1]);
        const parts: Part[] = [];
        const copiedTagOnly: Array<{ index: number; text: string }> = [];
        const cutOff = message.id ? cutOffNotes.get(message.id) : undefined;
        const cutOffParts: CutOffParts = {
            seq: cutOff?.seq ?? -1,
            calls: [],
            others: [],
            texts: [],
        };
        let otherParts = 0;
        for (const [contentIndex, content] of message.content.entries()) {
            if (paired.has(content)) continue;
            const part =
                callParts.get(content) ??
                (content.type === "tool-result"
                    ? nativeTool(undefined, { part: content, message })
                    : clonePreservingInstances(content));
            // Assistant text only: reasoning, tool calls and tool results keep their
            // bytes (signed thinking must replay exactly as the provider sent it).
            if (
                stripCopiedTags &&
                message.role === "assistant" &&
                part.type === "text" &&
                typeof part.text === "string"
            ) {
                if (
                    !modelAcceptsEmptyContent(draft.model.providerID) &&
                    part.text.trim().length > 0 &&
                    stripCopiedTagNotation(part.text).trim().length === 0
                )
                    copiedTagOnly.push({ index: parts.length, text: part.text });
                part.text = stripCopiedTagNotation(
                    part.text,
                    modelAcceptsEmptyContent(draft.model.providerID),
                );
            }
            if (message.id && syntheticIDs.has(message.id)) part.synthetic = true;
            if (cutOff?.parts.includes(contentIndex)) {
                if (part.type === "tool") cutOffParts.calls.push(String(part.callID));
                else cutOffParts.others.push(otherParts);
                if (part.type === "text") cutOffParts.texts.push(parts.length);
            }
            if (part.type !== "tool") otherParts += 1;
            parts.push(part);
        }
        if (!parts.length && message.content.length) continue;
        const byCallID = new Map<string, ToolBridge>();
        for (const part of parts) {
            const bridge = bridges.get(part);
            if (bridge && typeof part.callID === "string") byCallID.set(part.callID, bridge);
        }
        if (typeof message.id === "string") {
            bridgesByMessageID.set(message.id, byCallID);
            originalsByID.set(message.id, message);
        }
        const mapped: MessageLike = {
            info: {
                id,
                ...(id === undefined && message.id ? { hostSystemID: message.id } : {}),
                sessionID: draft.sessionID,
                role: message.role,
                ...(noteOwner === undefined ? {} : { hostOriginNoteOwner: noteOwner }),
                // Internal observation only: commit() projects content, not info,
                // back to the host's provider draft.
                time: id ? messageTimes.get(id) : undefined,
                // No `tools`: on this host `draft.tools` is the full definition of every
                // tool, not the per-message on/off map an OpenCode 1 message carries, so
                // no reader of `info.tools` can learn anything from it. Copied onto each
                // message it was tens of kilobytes per message, which made a
                // 10,000-message session a 200 MB module request that never answered.
                ...{
                    providerID: draft.model.providerID,
                    modelID: draft.model.id,
                    agent: draft.agent,
                },
            },
            parts,
        };
        if (hiddenTimes && mapped.info.time !== undefined) {
            const time = mapped.info.time;
            delete mapped.info.time;
            Object.defineProperty(mapped.info, "time", {
                value: time,
                enumerable: false,
                configurable: true,
                writable: true,
            });
        }
        if (cutOff) markCutOffParts(mapped.info, cutOffParts);
        // The host puts no result message behind a call the provider ran itself:
        // its result stays in this message.
        const providerRunCalls = [...byCallID]
            .filter(([, bridge]) => bridge.call?.providerExecuted === true)
            .map(([callID]) => callID);
        if (providerRunCalls.length > 0) markProviderRunCalls(mapped.info, providerRunCalls);
        originals.set(mapped, message);
        const instruction = instructionRows.get(nativeRowID(message) ?? "");
        if (message.role === "system" && instruction)
            markHostInstructionRow(mapped.info, instruction);
        markServedShapeRepair(mapped.info, copiedTagOnly);
        // The transform decides whether a restored covered instruction is served.
        if (isCoveredInstructionRow(message)) markCoveredInstructionRow(mapped.info);
        const instructionSource = instructionRowSource(message);
        if (instructionSource) markInstructionRowSource(mapped.info, instructionSource);
        if (typeof message.id !== "string") bridgesByCarrier.set(mapped, byCallID);
        messages.push(mapped);
    }
    const projection = {
        messages,
        // Sizing needs the same ordering as commit, including tool results that
        // are separated from their calls again here, but must not publish the
        // rendered messages or change the original synthetic heads.
        render(
            publish: boolean,
            sourceMessages: readonly MessageLike[] = messages,
            toolResultSources?: Map<Part, unknown>,
        ): V2Message[] {
            let head = 0;
            const rendered: V2Message[] = [];
            // Only Anthropic gets the general empty-text guard. Images whose
            // saved replacement is empty must be omitted on every provider so
            // switching providers cannot change an already served image marker.
            const emptyTextGuard = modelAcceptsEmptyContent(draft.model.providerID);
            const imageOmissions = getEmptyImageParts(sourceMessages);
            let omitted = 0;
            let emptyTextParts = 0;
            for (const message of sourceMessages) {
                const sourceID = message.info.id ?? message.info.hostSystemID;
                const original =
                    originals.get(message) ??
                    (typeof sourceID === "string" ? originalsByID.get(sourceID) : undefined);
                const id = message.info.syntheticHead
                    ? HEAD_IDS[head++]
                    : (original?.id ?? message.info.hostSystemID);
                const content: Part[] = [];
                const emptyImages = new Set<Part>();
                const following: V2Message[] = [];
                for (const [partIndex, candidate] of message.parts.entries()) {
                    const part = candidate as Part;
                    const bridge =
                        bridges.get(part) ??
                        (part.type === "tool" && typeof part.callID === "string"
                            ? bridgesFor(message)?.get(part.callID)
                            : undefined);
                    if (!bridge) {
                        if (part.type === "tool") {
                            const state = part.state as Part | undefined;
                            if (
                                typeof part.callID !== "string" ||
                                typeof part.tool !== "string" ||
                                !state ||
                                typeof state !== "object"
                            ) {
                                if (publish)
                                    rejectContentPart(
                                        message,
                                        part,
                                        "tool has no call ID, name, or state",
                                    );
                                continue;
                            }
                            content.push({
                                type: "tool-call",
                                id: part.callID,
                                name: part.tool,
                                input: state.input,
                            });
                            if (state.status === "completed" || state.status === "error") {
                                following.push({
                                    role: "tool",
                                    content: [
                                        {
                                            type: "tool-result",
                                            id: part.callID,
                                            name: part.tool,
                                            result: {
                                                type: state.status === "error" ? "error" : "text",
                                                value: toolStateContent(state),
                                            },
                                        },
                                    ],
                                });
                            }
                            continue;
                        }
                        if (part.type === "file") {
                            const mime = part.mime;
                            const url = part.url;
                            const prefix = `data:${mime};base64,`;
                            if (
                                typeof mime !== "string" ||
                                !/^image\/(png|jpeg|gif|webp)$/.test(mime) ||
                                typeof url !== "string" ||
                                !url.startsWith(prefix)
                            ) {
                                if (publish)
                                    rejectContentPart(
                                        message,
                                        part,
                                        "file is not an inline supported image",
                                    );
                                continue;
                            }
                            const asset = hostMediaAsset(url.slice(prefix.length), mime);
                            if (typeof asset === "string") {
                                if (publish)
                                    rejectContentPart(
                                        message,
                                        part,
                                        `host media unavailable: ${asset}`,
                                    );
                                continue;
                            }
                            content.push({ type: "media", media: asset });
                            continue;
                        }
                        if (!HOST_CONTENT_TYPES.has(String(part.type))) {
                            if (publish)
                                rejectContentPart(message, part, "unknown host content type");
                            continue;
                        }
                        const { synthetic: _synthetic, ...clean } = part;
                        const original =
                            hostPartTypes.has(clean.type) && !containsHostInstance(clean)
                                ? hostParts.get(contentKey(clean))
                                : undefined;
                        const projected = original ?? clean;
                        // Repair old saved parts and echoed assets here. Restored inline
                        // bytes stay flat until the hook has measured and saved the request.
                        if (
                            projected.type === "media" &&
                            !isHostInstance(projected.media) &&
                            !flatInlineMedia(projected)
                        ) {
                            content.push(repairMediaPart(message, partIndex, projected, publish));
                            continue;
                        }
                        if (imageOmissions.get(message.info.id ?? "")?.has(partIndex))
                            emptyImages.add(projected);
                        content.push(projected);
                        continue;
                    }
                    const state = part.state as Part;
                    if (bridge.native) {
                        // Converted OpenCode 1 store rows still carry `type: "tool"`. That is a
                        // session-store part, not an LLM content part; a surviving skeleton must
                        // become the same call/result pair as a native OpenCode 2 tool arc.
                        const native = bridge.native;
                        const callID = String(native.id ?? native.callID ?? part.callID);
                        const name = String(native.name ?? native.tool ?? part.tool);
                        content.push({ type: "tool-call", id: callID, name, input: state.input });
                        if (state.status === "completed" || state.status === "error") {
                            following.push({
                                role: "tool",
                                content: [
                                    {
                                        type: "tool-result",
                                        id: callID,
                                        name,
                                        result: {
                                            type: state.status === "error" ? "error" : "text",
                                            value: state.output,
                                        },
                                    },
                                ],
                            });
                        }
                        continue;
                    }
                    if (bridge.call) content.push({ ...bridge.call, input: state.input });
                    if (bridge.result && bridge.resultMessage) {
                        const result = {
                            ...bridge.result,
                            result:
                                state.output === bridge.output
                                    ? bridge.result.result
                                    : bridge.files && typeof state.output === "string"
                                      ? rebuildFileContent(
                                            bridge.files,
                                            state.output,
                                            state.attachments,
                                        )
                                      : {
                                            type: state.status === "error" ? "error" : "text",
                                            value: state.output,
                                        },
                        };
                        toolResultSources?.set(result, part);
                        if (bridge.resultMessage === original) content.push(result);
                        else following.push({ ...bridge.resultMessage, content: [result] });
                    }
                }
                const guarded = removeEmptyTextParts(
                    content,
                    rendered,
                    (part) => emptyTextGuard || emptyImages.has(part),
                );
                if (content.length || (!original?.content.length && guarded === 0)) {
                    const value: V2Message = {
                        ...original,
                        id,
                        role: message.info.role ?? "user",
                        content,
                    };
                    const existing = id ? existingHeads.get(id) : undefined;
                    rendered.push(
                        existing && publish ? Object.assign(existing, { content }) : value,
                    );
                } else if (emptyTextGuard || guarded > 0) {
                    omitted += 1;
                }
                emptyTextParts += guarded;
                rendered.push(...following);
            }
            if (
                publish &&
                omitted + emptyTextParts > 0 &&
                !emptyTextOmissionLogged.has(draft.sessionID)
            ) {
                emptyTextOmissionLogged.add(draft.sessionID);
                sessionLog(
                    draft.sessionID,
                    `v2 payload: left out ${omitted} emptied messages and ${emptyTextParts} empty text parts, ${emptyTextGuard ? "because Anthropic rejects an empty text block" : "to replay frozen image omissions"} (logged once per session)`,
                );
            }
            return rendered;
        },
        commit() {
            draft.messages.splice(0, draft.messages.length, ...projection.render(true));
        },
    };
    return projection;
}
