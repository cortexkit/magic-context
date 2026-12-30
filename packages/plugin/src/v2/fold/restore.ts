import { extname } from "node:path";
import { fileURLToPath } from "node:url";
import { isStoredStorageNotice } from "../hooks/storage-notice";
import type { V2Message } from "../hooks/types";
import type { MediaBlob, StoreRow, V2StoreReader } from "../store-reader";
import { hostMediaAsset } from "./host-media";

type Part = Record<string, unknown>;
interface Attachment {
    mime: string;
    /**
     * Base64 payload. Absent on a row OpenCode 2.3+ wrote with `experimental.media_blob`:
     * such a row keeps only `uri: "media:<sha256>"` and the bytes live in the host's blob
     * store, which the host reads back before it renders its own history.
     */
    data?: unknown;
    uri?: string;
    name?: string;
    description?: string;
    source: { type: string; uri?: string };
    mention?: { text?: string };
}
/**
 * How restored attachments are rendered. The context hook defers creating host
 * assets until after it has replayed any saved image strips. Other callers can
 * build the assets here. Missing payloads are replaced by a note in either case.
 */
export interface RestoreMedia {
    deferAssets?: boolean;
    /** The host's asset for a base64 payload, or why none could be built. */
    asset(data: string, mediaType: string): object | string;
    /** Called once per attachment replaced by the note. */
    unavailable(detail: { rowID: string; name?: string; mediaType: string; reason: string }): void;
    /**
     * The payload behind a blob-backed attachment (`uri: "media:<hash>"`), read from the
     * host's own store (`V2StoreReader.mediaBlob`): base64 and the saved path if on disk,
     * null when the host has no blob for the hash, undefined when it has no blob table. Without it a blob-backed
     * attachment becomes the note. A read that throws is not caught here: the store could
     * not be read, which is not the same as the host having no such attachment, so the
     * error fails the restore like any other failed read of the host's store.
     */
    blob?(hash: string, sessionID: string): MediaBlob | null | undefined;
}

/** The host's own assets, with no report when one cannot be built. */
export const HOST_RESTORE_MEDIA: RestoreMedia = { asset: hostMediaAsset, unavailable: () => {} };

/** The host's own assets, with blob-backed payloads read through `reader`. */
export function readerRestoreMedia(
    reader: Pick<V2StoreReader, "mediaBlob">,
    unavailable: RestoreMedia["unavailable"] = () => {},
    options?: Pick<RestoreMedia, "deferAssets">,
): RestoreMedia {
    return {
        ...options,
        asset: hostMediaAsset,
        unavailable,
        blob: (hash, sessionID) => reader.mediaBlob(hash, sessionID),
    };
}

/** Depends only on the stored row, so a replay of the same row produces the same bytes. */
export function unavailableAttachmentNote(name: string | undefined, mediaType: string): string {
    return `[Attachment ${name ? `"${name}" ` : ""}(${mediaType}) is not available in this restored history]`;
}

export function unavailableAttachmentLog({
    rowID,
    name,
    mediaType,
    reason,
}: Parameters<RestoreMedia["unavailable"]>[0]): string {
    return `v2 restore: attachment replaced by a note row=${rowID} name=${JSON.stringify(name ?? null)} mediaType=${mediaType} reason=${JSON.stringify(reason)}`;
}

/** The text OpenCode itself puts in place of a blob-backed attachment whose blob is gone. */
export function hostMissingMediaText(mediaType: string, name: string | undefined): string {
    return `[media unavailable: ${name === undefined ? mediaType : `${name} (${mediaType})`}]`;
}

type Payload = Attachment & { data: string };
const BLOB_HASH = /^[0-9a-f]{64}$/;

/**
 * What reading a `media:<sha256>` reference gave. Tagged, so no stored field can be
 * mistaken for the outcome: `found` with the base64 bytes, `missing` when the host has no
 * blob for the hash (the host then renders its own stand-in), or `unavailable` with the
 * reason they cannot be had without reading anything (no reader, no blob table, a
 * malformed hash). Errors from the read itself propagate; see `RestoreMedia.blob`.
 */
type BlobRead =
    | { kind: "found"; data: string; savedPath?: string }
    | { kind: "missing" }
    | { kind: "unavailable"; reason: string };

function readBlob(uri: string, sessionID: string, media: RestoreMedia): BlobRead {
    const hash = uri.slice("media:".length);
    if (!BLOB_HASH.test(hash))
        return { kind: "unavailable", reason: "malformed media blob reference" };
    if (!media.blob)
        return { kind: "unavailable", reason: "payload is stored in the host's media blob table" };
    const data = media.blob(hash, sessionID);
    if (data === undefined)
        return { kind: "unavailable", reason: "the host's store has no media blob table" };
    if (data === null) return { kind: "missing" };
    return typeof data === "string" ? { kind: "found", data } : { kind: "found", ...data };
}

/**
 * The attachment with its payload, as the host has it when it renders the row, or why
 * the payload cannot be had. The attachment is wrapped rather than returned as is: a
 * stored attachment may carry any extra field, and none of them may be read as the
 * outcome.
 *
 * With `experimental.media_blob` (OpenCode 2.3 and later) a row keeps only
 * `uri: "media:<sha256>"`. Before rendering its own history the host reads each such
 * blob by hash and turns the attachment back into the inline form: the `uri` key is
 * dropped and `data` is the base64 of the stored bytes. When no blob has that hash it
 * substitutes a text/plain attachment holding `[media unavailable: ...]`. Doing the
 * same here gives a restored row the same request bytes as the host's own rendering.
 */
function withPayload(
    file: Attachment,
    sessionID: string,
    media: RestoreMedia,
):
    | { kind: "payload"; file: Payload; savedPath?: string }
    | { kind: "unavailable"; reason: string } {
    if (typeof file.data === "string") return { kind: "payload", file: file as Payload };
    if (!file.uri?.startsWith("media:"))
        return { kind: "unavailable", reason: "attachment has no payload" };
    const read = readBlob(file.uri, sessionID, media);
    if (read.kind === "unavailable") return read;
    const { uri: _uri, ...inline } = file;
    if (read.kind === "found")
        return { kind: "payload", file: { ...inline, data: read.data }, savedPath: read.savedPath };
    return {
        kind: "payload",
        file: {
            ...inline,
            data: Buffer.from(hostMissingMediaText(file.mime, file.name)).toString("base64"),
            mime: "text/plain",
        },
    };
}

const isBlobFile = (entry: unknown): entry is Part & { uri: string } =>
    typeof entry === "object" &&
    entry !== null &&
    (entry as Part).type === "file" &&
    typeof (entry as Part).uri === "string" &&
    ((entry as Part).uri as string).startsWith("media:");

/**
 * A tool result's content as the host has it when it renders the row. With
 * `experimental.media_blob` a file in a tool result (an image the read tool returned) is
 * stored as `uri: "media:<sha256>"`; before rendering, the host turns it back into a
 * `data:` URI of the stored bytes, or into a text entry `[media unavailable: ...]` when no
 * blob has that hash. Passed through unchanged, the reference reached the provider as an
 * image whose base64 payload was the reference itself. Content of any other shape is
 * passed through as it always was.
 */
function toolContentWithPayloads(content: Part[], row: StoreRow, media: RestoreMedia): Part[] {
    if (!Array.isArray(content) || !content.some(isBlobFile)) return content;
    return content.map((entry): Part => {
        if (!isBlobFile(entry)) return entry;
        const mime = String(entry.mime);
        const name = typeof entry.name === "string" ? entry.name : undefined;
        const read = readBlob(entry.uri, row.session_id, media);
        if (read.kind === "missing")
            return { type: "text", text: hostMissingMediaText(mime, name) };
        if (read.kind === "found") return { ...entry, uri: `data:${mime};base64,${read.data}` };
        media.unavailable({ rowID: row.id, name, mediaType: mime, reason: read.reason });
        return { type: "text", text: unavailableAttachmentNote(name, mime) };
    });
}
const imageMimes = new Set(["image/png", "image/jpeg", "image/gif", "image/webp"]);
const mediaExtensions: Record<string, string> = {
    "image/png": ".png",
    "image/jpeg": ".jpg",
    "image/gif": ".gif",
    "image/webp": ".webp",
    "application/pdf": ".pdf",
};

/** Match the saved-file label OpenCode 2.6 puts before a pasted image or PDF. */
function savedMediaLabel(file: Attachment, savedPath: string): string {
    const nameExtension = extname(file.name ?? "");
    const extension = /^\.[A-Za-z0-9]{1,8}$/.test(nameExtension)
        ? nameExtension
        : mediaExtensions[file.mime];
    const label = [
        "The attached file",
        file.name ? `"${file.name}"` : undefined,
        file.mention?.text ? `(${file.mention.text})` : undefined,
    ]
        .filter((part) => part !== undefined)
        .join(" ");
    const copy = extension ? `copy it to a path ending in ${extension}` : "copy it";
    return `${label} is also saved, read-only, at "${savedPath}" (${file.mime}). To edit or move it, ${copy} and make the copy writable.`;
}

function attachmentParts(files: Attachment[], row: StoreRow, media: RestoreMedia): Part[] {
    const seen = new Map<string, Set<string>>();
    return files.flatMap((stored): Part[] => {
        const result = withPayload(stored, row.session_id, media);
        if (result.kind === "unavailable") {
            // Without its bytes the attachment cannot be rendered at all: handing the host
            // an asset with no payload fails every later request of the session while the
            // host prepares it. The note keeps the rest of the row usable.
            media.unavailable({
                rowID: row.id,
                name: stored.name,
                mediaType: stored.mime,
                reason: result.reason,
            });
            return [{ type: "text", text: unavailableAttachmentNote(stored.name, stored.mime) }];
        }
        const file = result.file;
        if (imageMimes.has(file.mime) && file.source.type === "inline" && file.mention?.text) {
            const key = JSON.stringify([
                file.mime,
                file.name ?? null,
                file.description ?? null,
                file.mention.text,
            ]);
            const payloads = seen.get(key) ?? new Set<string>();
            // A blob is addressed by the hash of its bytes, so two references to the same
            // hash carry the same payload; comparing the reference avoids comparing bytes.
            const payload = typeof stored.data === "string" ? stored.data : String(stored.uri);
            if (payloads.has(payload)) return [];
            payloads.add(payload);
            seen.set(key, payloads);
        }
        const uri = file.source.type === "uri" ? file.source.uri : undefined;
        const location = uri?.startsWith("file:") ? fileURLToPath(uri) : undefined;
        if (file.mime === "text/plain" || file.mime === "application/x-directory") {
            const directory = file.mime === "application/x-directory";
            return [
                {
                    type: "text",
                    text: `\n\n${[
                        directory
                            ? `Attached directory: ${location ?? file.name ?? uri ?? "directory"}`
                            : `Attached file: ${file.name ?? uri ?? "inline attachment"}`,
                        file.description === undefined
                            ? undefined
                            : `Description: ${file.description}`,
                        directory && !file.data.length ? undefined : "",
                        directory && !file.data.length
                            ? undefined
                            : Buffer.from(file.data, "base64").toString("utf8"),
                    ]
                        .filter((line) => line !== undefined)
                        .join("\n")}`,
                    metadata: {
                        attachment: {
                            source: file.source,
                            name: file.name,
                            description: file.description,
                        },
                    },
                },
            ];
        }
        if (!imageMimes.has(file.mime) && file.mime !== "application/pdf") return [];
        const metadata =
            file.description === undefined ? undefined : { description: file.description };
        const label = location
            ? `Attached file: ${location}`
            : result.savedPath && file.source.type === "inline"
              ? savedMediaLabel(file, result.savedPath)
              : undefined;
        const located = label ? [{ type: "text", text: label }] : [];
        if (media.deferAssets)
            return [
                ...located,
                {
                    type: "media",
                    data: file.data,
                    mediaType: file.mime,
                    filename: file.name,
                    metadata,
                    restoredAttachment: true,
                },
            ];
        const asset = media.asset(file.data, file.mime);
        if (typeof asset === "string") {
            media.unavailable({
                rowID: row.id,
                name: file.name,
                mediaType: file.mime,
                reason: asset,
            });
            return [
                ...located,
                { type: "text", text: unavailableAttachmentNote(file.name, file.mime) },
            ];
        }
        // Same keys, in the same order, as the host's own rendering of a stored attachment.
        return [...located, { type: "media", media: asset, filename: file.name, metadata }];
    });
}

// The next two functions follow `ranTool` and `assistant` in OpenCode's
// packages/core/src/session/runner/to-llm-message.ts, unchanged there from 2.3.0
// to 2.6.7, and keep its names so the two are easy to compare.

// Sessions migrated from V1 never recorded `time.ran`, so a completed call also counts as run.
const ranTool = (item: Part) =>
    item.type === "tool" &&
    ((item.time as Part | undefined)?.ran !== undefined ||
        (item.state as Part).status === "completed");

/**
 * Whether the row is an answer that was cut off. The provider can end a stream early
 * (the row gets an `error`), or Esc or a crash can (the error is `aborted`, or the row
 * has no `finish`).
 */
export function isCutOffAnswer(row: Pick<StoreRow, "type" | "data">): boolean {
    return (
        row.type === "assistant" && (row.data.error !== undefined || row.data.finish === undefined)
    );
}

/** The items of a cut-off answer the host still sends. */
function cutOffItems(data: StoreRow<"assistant">["data"]): Set<Part> {
    const message = data.content ?? [];
    const error = data.error as { type?: string } | undefined;
    // The host retries a failed stream from what had already happened: the local calls
    // that ran and everything before them.
    const kept =
        error === undefined || error.type === "aborted"
            ? message
            : message.slice(
                  0,
                  message
                      .map(
                          (item) => item.type === "tool" && item.executed !== true && ranTool(item),
                      )
                      .lastIndexOf(true) + 1,
              );
    // Calls cut off before they ran are left out; input errors stay so the model can
    // issue the call again.
    const items = kept.filter((item) => {
        if (item.type !== "tool" || ranTool(item)) return true;
        const state = item.state as { status?: string; error?: { type?: string } };
        return state.status === "error" && state.error?.type?.startsWith("tool.input") === true;
    });
    const isOutput = (item: Part) =>
        item.type === "tool" || (item.type === "text" && String(item.text).trim() !== "");
    return new Set(
        items.filter((item, index) =>
            // Reasoning is sent only once the model moved on to output.
            item.type === "reasoning" ? items.slice(index + 1).some(isOutput) : isOutput(item),
        ),
    );
}

/** Render retained store rows using GA's to-llm-message representation, not the lossy
 * historian projection. Tool results stay paired, and attachments retain their payloads.
 * The store remains read-only; the host's bounded recent-context is not a preservation source.
 *
 * `cutOff` decides what becomes of an answer that was cut off. `host` renders what the host
 * itself sends, from 2.3.0 on. `whole` keeps every part, as hosts before 2.3.0 and earlier
 * releases of this plugin do, and notes on the message which parts the host would leave out
 * (see cut-off-rows.ts for which rows get which).
 */
export function restoreRow(
    row: StoreRow,
    model: { providerID: string; id: string },
    media: RestoreMedia = HOST_RESTORE_MEDIA,
    cutOff: "host" | "whole" = "host",
): V2Message[] {
    const data = row.data;
    const make = (role: string, content: Part[], metadata: unknown = data.metadata): V2Message => ({
        id: row.id,
        role,
        content,
        ...(metadata === undefined ? {} : { metadata }),
    });
    if (row.type === "user") {
        const skills = (data.skills ?? []) as Array<{ text?: string }>;
        const content: Part[] = [
            ...skills.flatMap((skill) =>
                skill.text === undefined ? [] : [{ type: "text", text: skill.text }],
            ),
            ...(data.text ? [{ type: "text", text: data.text }] : []),
            ...attachmentParts((data.files ?? []) as Attachment[], row, media),
        ];
        const agents = (data.agents as unknown[])?.length ? { agents: data.agents } : undefined;
        // A stored attachment does not need synthetic metadata unless it is handed back
        // as a data URL. Keep that transport-only decision out of the replay record.
        const metadata =
            data.metadata === undefined &&
            !agents &&
            content.some((part) => part.restoredAttachment)
                ? undefined
                : { ...((data.metadata as Part) ?? {}), ...agents };
        return content.length ? [make("user", content, metadata)] : [];
    }
    // The host renders an instruction-update row as a bare system message with
    // neither the row id nor its metadata. Restoring it the same way keeps a
    // restored row byte-identical to the host-rendered one, so the request does
    // not change when the row moves between the restored range and the host's
    // own window, and an id-less row is never tagged or dropped as history.
    if (row.type === "system")
        return [{ role: "system", content: [{ type: "text", text: data.text ?? "" }] }];
    // The user can see storage notices in the conversation. History restoration
    // must leave them out of model requests just as the context hook does.
    if (row.type === "synthetic") {
        if (isStoredStorageNotice(row)) return [];
        // OpenCode stores this as a distinct row type. Mark the restored text so
        // turn counting does not treat it as a human prompt. The payload adapter
        // removes this internal flag before handing the request to the host.
        return [make("user", [{ type: "text", text: data.text ?? "", synthetic: true }])];
    }
    if (row.type === "skill") return [make("user", [{ type: "text", text: data.text ?? "" }])];
    if (row.type === "location-switched")
        return [
            make("user", [
                {
                    type: "text",
                    text: `The working directory has been changed to ${(data.location as { directory: string }).directory}.`,
                },
            ]),
        ];
    if (row.type === "shell")
        return (data.metadata as Part | undefined)?.background === true
            ? []
            : [
                  make("user", [
                      {
                          type: "text",
                          text: `The following shell command was executed by the user:\n\nCommand:\n${data.command}\n\nOutput:\n${(data.output as { output?: string } | undefined)?.output ?? ""}`,
                      },
                  ]),
              ];
    if (row.type !== "assistant") return [];
    const previousModel = data.model as { providerID: string; id: string };
    const sameProvider = previousModel?.providerID === model.providerID;
    const sameModel = sameProvider && previousModel?.id === model.id;
    const sent = isCutOffAnswer(row) ? cutOffItems(data) : undefined;
    const cut = sent !== undefined && cutOff === "host";
    // The last block of a cut-off answer may end in the middle, so its provider state is
    // not replayed.
    const tail = cut ? data.content?.at(-1) : undefined;
    const reuse = sameModel && (cut || data.error === undefined);
    const metadata = (state: unknown) =>
        state === undefined ? undefined : { [model.providerID]: state };
    const reasoningInterrupted =
        !cut &&
        data.content?.some(
            (part) =>
                part.type === "reasoning" &&
                part.time !== undefined &&
                (part.time as Part).completed === undefined,
        );
    const content: Part[] = [];
    const results: V2Message[] = [];
    const spans: Array<{ part: Part; start: number }> = [];
    for (const part of data.content ?? []) {
        spans.push({ part, start: content.length });
        if (cut && !sent.has(part)) continue;
        // Raw SQL rows bypass the host's legacy decoder. Current names win even
        // when explicitly undefined; legacy tool results then shallow-merge over
        // call data, just as OpenCode's SessionLegacy decoder does.
        let native =
            "native" in part ? part.native : part.type === "tool" ? part.providerState : part.state;
        if (
            part.type === "tool" &&
            part.providerResultState !== null &&
            typeof part.providerResultState === "object" &&
            !Array.isArray(part.providerResultState)
        )
            native = {
                ...(native !== null && typeof native === "object" && !Array.isArray(native)
                    ? native
                    : {}),
                ...part.providerResultState,
            };
        if (part.type === "text") {
            if (part.text !== "")
                content.push({
                    type: "text",
                    text: part.text,
                    providerMetadata: reuse && part !== tail ? metadata(native) : undefined,
                });
            continue;
        }
        if (part.type === "reasoning") {
            if (part.text !== "" || (reuse && !reasoningInterrupted && native !== undefined))
                content.push({
                    type:
                        cut || (data.error === undefined && !reasoningInterrupted)
                            ? "reasoning"
                            : "text",
                    text: part.text,
                    providerMetadata: reuse && !reasoningInterrupted ? metadata(native) : undefined,
                });
            continue;
        }
        const state = part.state as Part;
        const completed = state.status === "completed" || state.status === "error";
        const toolReuse = reuse || (sameModel && part.executed === true && completed);
        let input = state.input;
        if (state.status === "streaming" && typeof input === "string") {
            try {
                input = JSON.parse(input);
            } catch {
                /* An unfinished tool input is still text on GA. */
            }
        }
        content.push({
            type: "tool-call",
            id: part.id,
            name: part.name,
            input,
            providerExecuted: part.executed,
            providerMetadata: toolReuse ? metadata(native) : undefined,
        });
        if (!completed) continue;
        const toolContent = toolContentWithPayloads((state.content ?? []) as Part[], row, media);
        const single = toolContent.length === 1 ? toolContent[0] : undefined;
        const result: Part = {
            type: "tool-result",
            id: part.id,
            name: part.name,
            providerExecuted: part.executed,
            providerMetadata: (part.executed === true ? sameProvider : reuse)
                ? metadata(native)
                : undefined,
            // A finished tool-result part, in the shape `ToolResultPart.make` returns:
            // `{ type, value }`. `{ result, resultType }` is make's input, and
            // OpenCode 2.2's request schema rejects it, failing every request that
            // carries a restored failed call.
            result:
                state.status === "error"
                    ? { type: "error", value: { error: state.error, content: toolContent } }
                    : single?.type === "text"
                      ? { type: "text", value: single.text }
                      : { type: "content", value: toolContent },
        };
        if (part.executed === true) content.push(result);
        else results.push({ role: "tool", content: [result] });
    }
    if (content.length === 0) return results;
    const message = make("assistant", content);
    if (sent && !cut) {
        const parts = spans.flatMap(({ part, start }, index) =>
            sent.has(part) ? [] : content.map((_, at) => at).slice(start, spans[index + 1]?.start),
        );
        if (parts.length > 0) message.cutOff = { seq: row.seq, parts };
    }
    return [message, ...results];
}
