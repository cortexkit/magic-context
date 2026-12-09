import { createHash } from "node:crypto";

/**
 * One digest per request prefix that ends at a thinking/reasoning part: every
 * earlier message, plus that message cut after the part. Comparing two results
 * detects edits to bytes authenticated by a kept signature, or missing blocks.
 * Include reasoning without a visible signature too: a host may carry its
 * provider signature in fields this helper does not interpret.
 *
 * Each digest continues a chain over the messages in front of it, so every
 * message is serialized once. Serializing each prefix whole grew with the
 * number of reasoning parts times the size of the request: a recovery on a
 * session with about a thousand reasoning parts spent 50 seconds here.
 */
export function recoveryReasoningPrefixes(
    messages: readonly unknown[],
    partsKey: "parts" | "content",
): string[] {
    const prefixes: string[] = [];
    let before = "";
    for (let index = 0; index < messages.length; index++) {
        const message = messages[index] as Record<string, unknown> | null;
        const parts = message?.[partsKey];
        if (Array.isArray(parts)) {
            for (let p = 0; p < parts.length; p++) {
                const type = (parts[p] as { type?: string } | null)?.type;
                if (
                    type !== "thinking" &&
                    type !== "reasoning" &&
                    type !== "redactedThinking" &&
                    type !== "redacted_thinking"
                )
                    continue;
                prefixes.push(extend(before, { ...message, [partsKey]: parts.slice(0, p + 1) }));
            }
        }
        before = extend(before, message);
    }
    return prefixes;
}

/** The chain's next digest: the digest so far, then one more serialized message. */
function extend(before: string, message: unknown): string {
    return (
        createHash("sha256")
            .update(before)
            .update("\n")
            // A value JSON cannot represent is `null` inside an array, as it was
            // when the prefix was serialized as one array.
            .update(JSON.stringify(message) ?? "null")
            .digest("hex")
    );
}
