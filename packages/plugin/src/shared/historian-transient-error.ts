import {
    detectOverflow,
    plainTextLeadingStatus,
} from "../features/magic-context/overflow-detection";
import { OPENCODE2_FREE_LIMIT_KIND } from "./free-tier-notice";
import { hiddenProviderFailure, hiddenTerminalFailure } from "./hidden-provider-failure";
import { isHostTimeoutError } from "./model-suggestion-retry";

/**
 * Decide whether a failed historian prompt is worth retrying on the same model.
 *
 * Provider errors arrive as free text, so this is a keyword test, but every
 * keyword must stand alone: "auth" must not match "author", and status 500
 * must not match "250000" inside "prompt is too long: 250000 tokens". A
 * misread here either retries a request that can never succeed (twice more,
 * at full cost) or gives up on a provider blip.
 *
 * Shared by the OpenCode and Pi historian runners so both classify alike.
 */
const NON_TRANSIENT_WORDS =
    /(?<![a-z])(?:invalid[ _]request|bad[ _]request|unauthori[sz]ed|forbidden|authentication|authenticate|authorization|o?auth)(?![a-z])/i;
const NON_TRANSIENT_STATUS_TEXT = /(?:^| )400(?!\d)/;

const TRANSIENT_STATUS_TEXT = /(?<!\d)(?:429|500|502|503)(?!\d)/;
const TRANSIENT_PROVIDER_WORDS = /rate[ _]limit|timeout|econnreset|etimedout|overloaded/i;
const TRANSIENT_HTTP_STATUSES = new Set([429, 500, 502, 503]);

export function isTransientHistorianPromptError(message: string): boolean {
    if (NON_TRANSIENT_WORDS.test(message) || NON_TRANSIENT_STATUS_TEXT.test(message)) return false;
    return TRANSIENT_STATUS_TEXT.test(message) || TRANSIENT_PROVIDER_WORDS.test(message);
}

/** Read the OpenCode 2 provider error separately from the host's diagnostic context. */
export function isTransientHiddenHistorianFailure(error: unknown): boolean {
    // The host's request timer can fire while the child is still running.
    if (isHostTimeoutError(error)) return false;
    const failure = hiddenTerminalFailure(error) ?? hiddenProviderFailure(error);
    const { status, kinds, texts } = failure;
    // OpenCode 2 reports Zen quota exhaustion separately from ordinary rate limits.
    if (kinds.includes(OPENCODE2_FREE_LIMIT_KIND)) return false;
    const labels = kinds.join(" ");
    // A provider can report a context refusal under a generic status or mention a
    // retry-like code in its prose. Neither changes the rejected prompt's size.
    if (
        kinds.some((kind) => /(?:^|[.])context[-_.]?overflow(?:error)?$/i.test(kind)) ||
        detectOverflow(error).isOverflow
    )
        return false;
    if (NON_TRANSIENT_WORDS.test(labels) || texts.some((text) => NON_TRANSIENT_WORDS.test(text)))
        return false;
    const http = status ?? texts.map(plainTextLeadingStatus).find((code) => code !== undefined);
    if (http !== undefined && TRANSIENT_HTTP_STATUSES.has(http)) return true;
    return (
        TRANSIENT_PROVIDER_WORDS.test(labels) ||
        texts.some((text) => TRANSIENT_PROVIDER_WORDS.test(text))
    );
}
