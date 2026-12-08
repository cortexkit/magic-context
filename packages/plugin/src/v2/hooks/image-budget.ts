import { compareSemverCore } from "../../hooks/auto-update-checker/semver";
import { isRecord } from "../../shared/record-type-guard";
import type { V2Message } from "./types";

// OpenCode v2.4.6, packages/core/src/session/model-request.ts: the fixed image
// budget runs after the context hook. The learned retry limits are not exposed
// to plugins; this models only the fixed budget, not the host's media validation.
const FIRST_HOST_VERSION = "2.4.6";
const IMAGE_BYTES_TRIGGER = 25 * 1024 * 1024;
const IMAGE_BYTES_TARGET = 15 * 1024 * 1024;
export const IMAGE_REMOVED_NOTICE =
    "[This image was removed to reduce the request size and is no longer visible. Do not make claims about its contents from memory. If needed, retrieve it again with an available tool or ask the user to attach it again.]";

export function hasPostHookImageBudget(version: string | undefined): boolean {
    if (version === undefined) return false;
    const order = compareSemverCore(version, FIRST_HOST_VERSION) ?? -1;
    return order > 0 || (order === 0 && !version.split("+", 1)[0].includes("-"));
}

type Part = V2Message["content"][number];

function isImageMime(mime: unknown): boolean {
    return (
        typeof mime === "string" && mime.split(";", 1)[0].trim().toLowerCase().startsWith("image/")
    );
}

function assetBytes(part: Part): number | undefined {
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

/** Price a copy in host request order; the draft handed back to OpenCode is untouched. */
export function budgetImageSizingMessages(messages: V2Message[]): V2Message[] {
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

    const notice = { type: "text", text: IMAGE_REMOVED_NOTICE };
    return messages.map((message) => {
        if (cut === 0) return message;
        let changed = false;
        const content = message.content.map((part) => {
            if (cut === 0) return part;
            if (assetBytes(part) !== undefined) {
                cut--;
                changed = true;
                return notice;
            }
            const items = toolContent(part);
            if (!items) return part;
            let replaced = false;
            const value = items.map((item) => {
                if (cut === 0 || fileBytes(item) === undefined) return item;
                cut--;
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
