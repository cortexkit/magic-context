export const INVALID_EMBEDDING_INDEX_MESSAGE =
    "response data[].index values were missing, duplicated or out of range";

/**
 * Map each embedding to its input, even when the endpoint reorders its reply.
 * When no item has an `index`, use array order. Otherwise, a missing or
 * undefined `index` means 0: Google's OpenAI-compatible endpoint encodes its
 * replies as proto3 JSON, which leaves out fields whose value is zero. Null is
 * not a missing index. Return null if any index is not an integer, is out of
 * range, or is used more than once.
 */
export function responseSlots(
    items: readonly { index?: unknown }[],
    inputCount: number,
): number[] | null {
    if (items.every((item) => item?.index === undefined)) {
        return items.map((_, position) => position);
    }
    const slots: number[] = [];
    const seen = new Set<number>();
    for (const item of items) {
        if (!item || typeof item !== "object") return null;
        const index = item.index === undefined ? 0 : item.index;
        if (
            typeof index !== "number" ||
            !Number.isInteger(index) ||
            index < 0 ||
            index >= inputCount ||
            seen.has(index)
        ) {
            return null;
        }
        seen.add(index);
        slots.push(index);
    }
    return slots;
}
