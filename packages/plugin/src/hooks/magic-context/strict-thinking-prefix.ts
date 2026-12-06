import { isRecord } from "../../shared/record-type-guard";

/** Compare m[0]/m[1] text and muralDataUrl image with the two knowledge messages last served. */
export function servedPrefixMatches(args: {
    messages: readonly unknown[] | null | undefined;
    m0Text: string | null | undefined;
    m1Text: string | null | undefined;
    muralDataUrl?: string | null;
}): boolean {
    const heads = args.messages?.slice(0, 2);
    if (!heads || heads.length !== 2 || args.m0Text == null || args.m1Text == null) return false;
    const text = (message: unknown): string | undefined => {
        if (!isRecord(message)) return undefined;
        if (typeof message.content === "string") return message.content;
        const parts = Array.isArray(message.parts) ? message.parts : message.content;
        if (!Array.isArray(parts)) return undefined;
        return parts
            .filter(isRecord)
            .filter((part) => part.type === "text")
            .map((part) => String(part.text ?? ""))
            .join("");
    };
    if (text(heads[0]) !== args.m0Text || text(heads[1]) !== args.m1Text) return false;
    const head = heads[0];
    if (!isRecord(head)) return false;
    const parts = Array.isArray(head.parts) ? head.parts : head.content;
    if (!Array.isArray(parts)) return !args.muralDataUrl;
    const images = parts
        .filter(isRecord)
        .filter((part) => part.type === "image" || part.type === "file");
    if (!args.muralDataUrl) return images.length === 0;
    if (images.length !== 1) return false;
    const image = images[0];
    const url =
        typeof image.url === "string"
            ? image.url
            : typeof image.data === "string" && typeof image.mimeType === "string"
              ? `data:${image.mimeType};base64,${image.data}`
              : undefined;
    return url === args.muralDataUrl;
}

/**
 * The m[0]/m[1] text and mural image of a head pair as a request carries it,
 * read the way servedPrefixMatches reads the served pair. Null when either
 * message carries no text.
 */
export function headPairOf(
    messages: readonly unknown[],
): { m0Text: string; m1Text: string; muralDataUrl: string | null } | null {
    if (messages.length !== 2) return null;
    const text = (message: unknown): string | undefined => {
        if (!isRecord(message)) return undefined;
        if (typeof message.content === "string") return message.content;
        const parts = Array.isArray(message.parts) ? message.parts : message.content;
        if (!Array.isArray(parts)) return undefined;
        return parts
            .filter(isRecord)
            .filter((part) => part.type === "text")
            .map((part) => String(part.text ?? ""))
            .join("");
    };
    const m0Text = text(messages[0]);
    const m1Text = text(messages[1]);
    if (m0Text === undefined || m1Text === undefined) return null;
    const head = messages[0];
    const parts = isRecord(head)
        ? Array.isArray(head.parts)
            ? head.parts
            : head.content
        : undefined;
    const image = Array.isArray(parts)
        ? parts.filter(isRecord).find((part) => part.type === "image" || part.type === "file")
        : undefined;
    const muralDataUrl =
        image === undefined
            ? null
            : typeof image.url === "string"
              ? image.url
              : typeof image.data === "string" && typeof image.mimeType === "string"
                ? `data:${image.mimeType};base64,${image.data}`
                : null;
    return { m0Text, m1Text, muralDataUrl };
}
