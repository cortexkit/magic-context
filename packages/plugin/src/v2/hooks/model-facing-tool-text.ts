/**
 * The text OpenCode 2 sends the model for a completed tool call, and how to add
 * to it. OpenCode 2's Tool.execute runs the `execute.after` hooks on the draft
 * result and then builds the model's content from it: a string `content`
 * becomes one text part, a non-empty `content` array is sent as it is, and
 * otherwise the model gets `output`, a string as it is and any other value as
 * JSON (2.0.22, the `So`/`Jd` helpers right after
 * `trigger("tool","execute.after",R)` in Tool.execute). Hooks change the
 * result by editing the draft in place.
 */
export interface ModelFacingToolText {
    /** The text parts the model will receive, joined. */
    text: string;
    /**
     * Make the model receive `updated` instead, where `updated` is `text` with
     * something appended. Returns false when the result cannot carry it.
     */
    deliver(updated: string): boolean;
}

type DraftResult = { content?: unknown; output?: unknown };

function textOfParts(parts: readonly unknown[]): string {
    return parts
        .map((part) => {
            if (typeof part === "string") return part;
            if (!part || typeof part !== "object") return "";
            const record = part as { text?: unknown; value?: unknown };
            if (typeof record.text === "string") return record.text;
            if (typeof record.value === "string") return record.value;
            return "";
        })
        .filter(Boolean)
        .join("\n");
}

/**
 * Returns undefined when the model receives something other than text the
 * plugin can extend: a structured `output` sent as JSON, or no result at all.
 * A reminder must not be counted for such a result, because it could not be
 * delivered with it.
 */
export function modelFacingToolText(
    result: DraftResult | undefined,
): ModelFacingToolText | undefined {
    if (!result) return undefined;
    const { content } = result;
    if (typeof content === "string") {
        return {
            text: content,
            deliver(updated) {
                result.content = updated;
                return true;
            },
        };
    }
    if (Array.isArray(content) && content.length > 0) {
        const text = textOfParts(content);
        return {
            text,
            deliver(updated) {
                if (!updated.startsWith(text)) return false;
                content.push({ type: "text", text: updated.slice(text.length) });
                return true;
            },
        };
    }
    if (typeof result.output === "string") {
        // The model sees the string `output` itself. A string `content` takes
        // its place on the wire and leaves `output`, the tool's declared
        // value, unchanged.
        return {
            text: result.output,
            deliver(updated) {
                result.content = updated;
                return true;
            },
        };
    }
    return undefined;
}
