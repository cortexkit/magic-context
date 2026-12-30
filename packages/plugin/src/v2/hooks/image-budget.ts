import {
    estimateMessageTokens,
    estimatePartImageTokens,
} from "../../hooks/magic-context/final-wire-token-estimate";
import { flatInlineMedia } from "../../hooks/magic-context/image-token-estimate";
import {
    type InlineImageCheck,
    type KnownTextFacts,
    knownTextFacts,
} from "../../hooks/magic-context/known-texts";
import { estimateTokens } from "../../hooks/magic-context/read-session-formatting";
import { isRecord } from "../../shared/record-type-guard";
import { compareReleaseNumbers } from "../../shared/semver";
import { projectRequestSizingMessages } from "./payload";
import type { SessionContext, V2Message } from "./types";

// OpenCode validates images before applying the fixed 25/15 MiB budget in
// model-request.ts. From 2.6.0 a byte-only cut leaves remote images in place.
// The host's separate non-image budgets and learned retry bounds are not modeled.
const FIRST_HOST_VERSION = "2.4.6";
const IMAGE_BYTES_TRIGGER = 25 * 1024 * 1024;
const IMAGE_BYTES_TARGET = 15 * 1024 * 1024;
export const IMAGE_REMOVED_NOTICE =
    "[This image was removed to reduce the request size and is no longer visible. Do not make claims about its contents from memory. If needed, retrieve it again with an available tool or ask the user to attach it again.]";

export function hasPostHookImageBudget(version: string | undefined): boolean {
    return atLeastHostVersion(version, FIRST_HOST_VERSION);
}

function atLeastHostVersion(version: string | undefined, minimum: string): boolean {
    if (version === undefined) return false;
    const order = compareReleaseNumbers(version, minimum) ?? -1;
    return order > 0 || (order === 0 && !version.split("+", 1)[0].includes("-"));
}

type Part = V2Message["content"][number];

export interface ImageBudgetModel {
    runtimeProvider: string;
    imageInput: boolean;
}

function isImageMime(mime: unknown): mime is string {
    return (
        typeof mime === "string" && mime.split(";", 1)[0].trim().toLowerCase().startsWith("image/")
    );
}

function assetBytes(part: Part): number | undefined {
    const flat = flatInlineMedia(part);
    if (flat && isImageMime(flat.mediaType)) return flat.data.length;
    if (part.type !== "media" || !isRecord(part.media) || !isImageMime(part.media.mediaType))
        return;
    const source = part.media.source;
    if (isRecord(source)) {
        if (source.type === "base64" && typeof source.data === "string") return source.data.length;
        if (source.type === "bytes" && source.data instanceof Uint8Array)
            return Math.ceil(source.data.byteLength / 3) * 4;
    }
    return 0;
}

function toolContent(part: Part): Part[] | undefined {
    if (
        part.type === "tool-result" &&
        isRecord(part.result) &&
        part.result.type === "content" &&
        Array.isArray(part.result.value)
    )
        return part.result.value;
}

function fileBytes(item: Part): number | undefined {
    if (item.type !== "file" || !isImageMime(item.mime) || typeof item.uri !== "string") return;
    return item.uri.startsWith("data:") ? item.uri.length : 0;
}

export function hasDeclaredImages(messages: V2Message[]): boolean {
    return messages.some((message) =>
        message.content.some(
            (part) =>
                assetBytes(part) !== undefined ||
                toolContent(part)?.some((item) => fileBytes(item) !== undefined),
        ),
    );
}

const ascii = (bytes: Uint8Array, start: number, end: number) =>
    String.fromCharCode(...bytes.subarray(start, end));
const starts = (bytes: Uint8Array, ...signature: number[]) =>
    signature.every((value, index) => bytes[index] === value);

function isText(bytes: Uint8Array): boolean {
    if (!bytes.length) return true;
    if (bytes.includes(0)) return false;
    try {
        new TextDecoder("utf-8", { fatal: true }).decode(bytes, { stream: true });
    } catch {
        return false;
    }
    return (
        bytes.reduce((n, byte) => n + Number(byte < 9 || (byte > 13 && byte < 32)), 0) /
            bytes.length <=
        0.3
    );
}

// Image validation delegates to mime.ts:9–30 and the
// container sniffer in packages/ai/src/utils/media-type.ts:10–67.
function sniffImageInput(bytes: Uint8Array): string | undefined {
    if (starts(bytes, 0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a)) return "image/png";
    if (starts(bytes, 0xff, 0xd8, 0xff)) return "image/jpeg";
    if (["GIF87a", "GIF89a"].includes(ascii(bytes, 0, 6))) return "image/gif";
    if (ascii(bytes, 0, 2) === "BM" && bytes.length >= 18) {
        const header = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
        const dib = header.getUint32(14, true);
        if (
            [12, 16, 40, 52, 56, 64, 108, 124].includes(dib) &&
            header.getUint32(10, true) >= 14 + dib
        )
            return "image/bmp";
    }
    if (ascii(bytes, 0, 5) === "%PDF-") return "application/pdf";
    if (bytes.length >= 12) {
        const kind = ascii(bytes, 8, 12);
        const container = ascii(bytes, 0, 4);
        if (container === "RIFF") {
            if (kind === "WEBP") return "image/webp";
            if (kind === "WAVE") return "audio/wav";
            if (kind === "AVI ") return "video/x-msvideo";
        }
        if (container === "FORM" && ["AIFF", "AIFC"].includes(kind)) return "audio/aiff";
        if (ascii(bytes, 4, 8) === "ftyp") {
            const boxEnd = Math.min(
                new DataView(bytes.buffer, bytes.byteOffset).getUint32(0),
                bytes.length,
            );
            const generic = kind === "mif1" || kind === "msf1";
            if (kind === "avif" || kind === "avis") return "image/avif";
            if (generic) {
                for (let i = 16; i + 4 <= boxEnd; i += 4)
                    if (["avif", "avis"].includes(ascii(bytes, i, i + 4))) return "image/avif";
            }
            if (generic || ["heic", "heix", "hevc", "hevx"].includes(kind)) return "image/heic";
            if (kind === "qt  ") return "video/quicktime";
            if (kind === "M4A ") return "audio/mp4";
            return "video/mp4";
        }
    }
    if (starts(bytes, 0x1a, 0x45, 0xdf, 0xa3))
        return ascii(bytes, 4, 64).includes("\x42\x82\x88matroska")
            ? "video/x-matroska"
            : "video/webm";
    const id3Version = bytes[3] ?? 0;
    if (ascii(bytes, 0, 3) === "ID3" && id3Version >= 2 && id3Version <= 4) return "audio/mpeg";
    if (bytes.length >= 3 && bytes[0] === 0xff) {
        const flags = bytes[1] ?? 0;
        const rate = bytes[2] ?? 0;
        if ((flags & 0xf6) === 0xf0) return "audio/aac";
        const layer = (flags >> 1) & 3;
        if (
            (flags & 0xe0) === 0xe0 &&
            ((flags >> 3) & 3) !== 1 &&
            (layer === 1 || layer === 2) &&
            rate >> 4 !== 15 &&
            ((rate >> 2) & 3) !== 3
        )
            return "audio/mpeg";
    }
    if (starts(bytes, 0x4f, 0x67, 0x67, 0x53, 0))
        return ascii(bytes, 28, 35) === "\x80theora" ? "video/ogg" : "audio/ogg";
    if (ascii(bytes, 0, 4) === "fLaC") return "audio/flac";
    const pdf = ascii(bytes, 0, 1024).search(/%PDF-\d\.\d\s*%[\x80-\xff]{4}/);
    if (pdf > 0 && isText(bytes.subarray(0, pdf)) && !isText(bytes)) return "application/pdf";
}

const BASE64 = /^[A-Za-z0-9+/]*={0,2}$/;
const XAI_IMAGE_TYPES = new Set(["image/png", "image/jpeg", "image/webp"]);
type ImageUpdate = { note: string } | { mime: string } | undefined;

function checkInlineImage(inline: string): InlineImageCheck {
    const clean = /\s/.test(inline) ? inline.replace(/\s+/g, "") : inline;
    if (
        !clean.length ||
        clean.length % 4 === 1 ||
        !BASE64.test(clean) ||
        (clean.endsWith("=") && clean.length % 4 !== 0)
    )
        return { valid: false, detected: undefined };
    const sample = /\s/.test(inline.slice(0, 96))
        ? inline.slice(0, 256).replace(/\s+/g, "")
        : inline;
    const length = Math.min(sample.length, 64);
    const detected =
        length >= 4
            ? sniffImageInput(Buffer.from(sample.slice(0, length - (length % 4)), "base64"))
            : undefined;
    return { valid: true, detected };
}

// mime.ts:33–56 strips whitespace for validation, then sniffs only a prefix.
// The original base64 length (including any whitespace) is the budget size.
function imageUpdate(
    model: ImageBudgetModel,
    mime: string,
    name: unknown,
    inline?: string | Uint8Array,
    /** The data URI that `inline` is the data of. */
    dataUri?: string,
): ImageUpdate {
    const declared = mime.split(";", 1)[0].trim().toLowerCase();
    const label = typeof name === "string" && name ? `"${name}"` : "image";
    const reject = (reason: string) => ({
        note: `ERROR: Cannot read ${label} (${reason}). Inform the user.`,
    });
    let detected: string | undefined;
    if (typeof inline === "string") {
        const field: keyof KnownTextFacts = dataUri === undefined ? "base64Image" : "dataUriImage";
        const facts = knownTextFacts(dataUri ?? inline);
        const check = facts?.[field] ?? checkInlineImage(inline);
        if (facts) facts[field] = check;
        if (!check.valid) return reject("the image data is empty or not valid base64");
        detected = check.detected;
    } else if (inline !== undefined) {
        if (!inline.byteLength) return reject("the image data is empty or not valid base64");
        detected = sniffImageInput(inline.subarray(0, 64));
    }
    if (detected && !detected.startsWith("image/"))
        return reject(`unsupported image format: ${detected}`);
    const effective = detected ?? declared;
    if (!model.imageInput) return reject("this model does not support image input");
    if (model.runtimeProvider === "xai" && !XAI_IMAGE_TYPES.has(effective))
        return reject(`this model does not support ${effective} input`);
    return effective === declared ? undefined : { mime: effective };
}

function mapChanged<T>(items: T[], map: (item: T) => T): T[] {
    let result: T[] | undefined;
    for (const [i, item] of items.entries()) {
        const next = map(item);
        if (!result && next !== item) result = items.slice(0, i);
        result?.push(next);
    }
    return result ?? items;
}

function validateImages(messages: V2Message[], model: ImageBudgetModel): V2Message[] {
    return mapChanged(messages, (message) => {
        const content = mapChanged(message.content, (part) => {
            const flat = flatInlineMedia(part);
            if (flat && isImageMime(flat.mediaType)) {
                const update = imageUpdate(model, flat.mediaType, part.filename, flat.data);
                if (!update) return part;
                return "note" in update
                    ? { type: "text", text: update.note }
                    : { ...part, mediaType: update.mime };
            }
            if (
                part.type === "media" &&
                isRecord(part.media) &&
                isImageMime(part.media.mediaType)
            ) {
                const source = part.media.source;
                const inline =
                    isRecord(source) &&
                    ((source.type === "base64" && typeof source.data === "string") ||
                        (source.type === "bytes" && source.data instanceof Uint8Array))
                        ? source.data
                        : undefined;
                const update = imageUpdate(model, part.media.mediaType, part.filename, inline);
                if (!update) return part;
                if ("note" in update) return { type: "text", text: update.note };
                return { ...part, media: { ...part.media, mediaType: update.mime } };
            }
            const items = toolContent(part);
            if (!items) return part;
            const value = mapChanged(items, (item) => {
                if (item.type !== "file" || !isImageMime(item.mime)) return item;
                // One read: the check of a text must be kept only for that same text.
                const uri: unknown = item.uri;
                if (typeof uri !== "string") return item;
                const data = /^data:[^,]*;base64,/i.test(uri)
                    ? uri.slice(uri.indexOf(",") + 1)
                    : undefined;
                const dataUri = data === undefined ? undefined : uri;
                const update = imageUpdate(model, item.mime, item.name, data, dataUri);
                if (!update) return item;
                if ("note" in update) return { type: "text", text: update.note };
                return {
                    ...item,
                    mime: update.mime,
                    uri: data === undefined ? uri : `data:${update.mime};base64,${data}`,
                };
            });
            return value === items ? part : { ...part, result: { type: "content", value } };
        });
        return content === message.content ? message : { ...message, content };
    });
}

/** Project declared images through validation before the fixed byte budget. */
export function projectImageBudget(
    messages: V2Message[],
    model: ImageBudgetModel | undefined,
    version?: string,
) {
    if (!model) return { messages, evictedImages: false };
    const validated = validateImages(messages, model);
    const budgeted = budgetImageSizingMessages(validated, version);
    return { messages: budgeted, evictedImages: budgeted !== validated };
}

/** Price the untrimmed draft when a refreshed model list cannot prove what OpenCode evicts. */
export function untrimmedImageTokenOverhead(messages: V2Message[]) {
    const images: { part: Part; bucket: "conversation" | "toolCall" }[] = [];
    let bytes = 0;
    for (const message of messages) {
        for (const part of message.content) {
            const size = assetBytes(part);
            if (size !== undefined) {
                bytes += size;
                images.push({ part, bucket: "conversation" });
            }
            for (const item of toolContent(part) ?? []) {
                const fileSize = fileBytes(item);
                if (fileSize === undefined) continue;
                bytes += fileSize;
                images.push({
                    part: { type: "file", mime: item.mime, url: item.uri },
                    bucket: "toolCall",
                });
            }
        }
    }
    if (bytes <= IMAGE_BYTES_TRIGGER) return undefined;
    const noticeTokens = estimateTokens(IMAGE_REMOVED_NOTICE);
    const extra = { conversation: 0, toolCall: 0 };
    for (const { part, bucket } of images) {
        // A removal notice can cost more than keeping a tiny image.
        extra[bucket] += Math.max(0, noticeTokens - estimatePartImageTokens(part));
    }
    return extra;
}

/** Price changed tool results with the same projection as the final request. */
export function imageBudgetToolTokenDeltas(
    draft: SessionContext,
    budgeted: V2Message[],
    sources: ReadonlyMap<Part, unknown>,
): Map<unknown, number> {
    const deltas = new Map<unknown, number>();
    for (const [i, after] of budgeted.entries()) {
        const before = draft.messages[i]!;
        if (before === after) continue;
        for (const [j, result] of after.content.entries()) {
            const original = before.content[j]!;
            const source = sources.get(original);
            if (original === result || !source) continue;
            const count = (part: Part) =>
                estimateMessageTokens(
                    projectRequestSizingMessages(draft, [{ ...before, content: [part] }])[0]!,
                ).toolCall;
            deltas.set(source, (deltas.get(source) ?? 0) + count(result) - count(original));
        }
    }
    return deltas;
}

/** Price a copy in host request order; the draft handed back to OpenCode is untouched. */
export function budgetImageSizingMessages(messages: V2Message[], version?: string): V2Message[] {
    const sizes: number[] = [];
    let cut = 0;
    let kept = 0;
    const observe = (size: number | undefined) => {
        if (size === undefined) return;
        sizes.push(size);
        kept += size;
        // The trigger applies to each growing prefix, not to the total at the
        // end. Images after a cut may grow the kept payload above the target.
        if (kept > IMAGE_BYTES_TRIGGER) {
            while (kept > IMAGE_BYTES_TARGET) kept -= sizes[cut++];
        }
    };
    for (const message of messages) {
        for (const part of message.content) {
            observe(assetBytes(part));
            for (const item of toolContent(part) ?? []) observe(fileBytes(item));
        }
    }
    if (cut === 0) return messages;

    const keepRemote = atLeastHostVersion(version, "2.6.0");
    const shouldReplace = (size: number | undefined) => {
        if (cut === 0 || size === undefined) return false;
        cut--;
        // A remote image occupies a slot but contributes no inline bytes.
        return !keepRemote || size !== 0;
    };
    const notice = { type: "text", text: IMAGE_REMOVED_NOTICE };
    return messages.map((message) => {
        if (cut === 0) return message;
        let changed = false;
        const content = message.content.map((part) => {
            if (cut === 0) return part;
            const size = assetBytes(part);
            if (size !== undefined) {
                if (!shouldReplace(size)) return part;
                changed = true;
                return notice;
            }
            const items = toolContent(part);
            if (!items) return part;
            let replaced = false;
            const value = items.map((item) => {
                if (!shouldReplace(fileBytes(item))) return item;
                replaced = true;
                return notice;
            });
            if (!replaced) return part;
            changed = true;
            // Once all files are gone, present the remaining prose as text so
            // the sizing adapter doesn't tokenize the content array as JSON.
            const result = value.some((item) => item.type === "file")
                ? { type: "content", value }
                : {
                      type: "text",
                      value: value.map((item) => item.text ?? "").join("\n"),
                  };
            return { ...part, result };
        });
        return changed ? { ...message, content } : message;
    });
}
