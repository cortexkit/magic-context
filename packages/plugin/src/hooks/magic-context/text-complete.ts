import { stripPersistedAssistantText } from "./tag-content-primitives";

/**
 * Persistence-boundary strip for assistant completions (`experimental.text.complete`).
 *
 * 1. **Leading well-formed runs** — `^(§N§\s*)+` removes canonical mimicked prefixes
 *    at the start so persisted text stays clean; the transform layer re-injects the
 *    authoritative `§N§ ` from DB tag state on the next pass.
 *
 * 2. **Global complete pairs** — `/§\d+§/g` removes whole cargo-cult `§N§` tokens
 *    mid-text without leaving digit residue (unlike stripping `§` alone).
 *
 * 3. **Global malformed hybrids** — `§N">§…` shapes from compartment/XML confusion.
 *
 * 4. **Dangling tags** — an improvised closer identifies a copied tag anywhere.
 *    At the start, a space after the number also identifies a prefix on the
 *    next transform pass. Other section signs and bare numbers are left alone.
 *
 * Does not affect user message text (hook is assistant-only) or transform-injected
 * sentinels like `[dropped §N§]`.
 */

export function createTextCompleteHandler(
    providerForSession?: (sessionID: string) => string | undefined,
) {
    return async (
        _input: { sessionID: string; messageID: string; partID: string },

        output: { text: string },
    ): Promise<void> => {
        output.text = stripPersistedAssistantText(
            output.text,
            providerForSession ? providerForSession(_input.sessionID) === "anthropic" : true,
        );
    };
}
