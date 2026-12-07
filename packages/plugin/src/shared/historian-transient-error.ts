import {
    detectOverflow,
    isProviderSizeRefusal,
    plainTextLeadingStatus,
} from "../features/magic-context/overflow-detection";
import { hiddenProviderFailure } from "./hidden-provider-failure";
import { isRecord } from "./record-type-guard";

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
const NON_TRANSIENT_PATTERN =
    /(?<![a-z])(?:invalid[ _]request|bad[ _]request|unauthori[sz]ed|forbidden|authentication|authenticate|authorization|o?auth)(?![a-z])|(?:^| )400(?!\d)/;

const TRANSIENT_PATTERN =
    /(?<!\d)(?:429|500|502|503)(?!\d)|rate[ _]limit|timeout|econnreset|etimedout|overloaded/;

const TRANSIENT_PROVIDER_WORDS = /rate[ _.-]?limit|timeout|econnreset|etimedout|overloaded/i;
const TRANSIENT_HTTP_STATUSES = new Set([429, 500, 502, 503]);

export function isTransientHistorianPromptError(message: string): boolean {
    const normalized = message.toLowerCase();
    if (NON_TRANSIENT_PATTERN.test(normalized)) return false;
    return TRANSIENT_PATTERN.test(normalized);
}

/** Read the OpenCode 2 provider error separately from the host's diagnostic context. */
export function isTransientHiddenHistorianFailure(error: unknown): boolean {
    const raw = isRecord(error) ? (error.hostError ?? error.cause ?? error) : error;
    const { status, kinds, message = "" } = hiddenProviderFailure(raw);
    const labels = kinds.join(" ");
    // A provider can report a context refusal under a generic status or mention a
    // retry-like code in its prose. Neither changes the rejected prompt's size.
    if (
        kinds.some((kind) => /(?:^|[.])context[-_.]?overflow(?:error)?$/i.test(kind)) ||
        detectOverflow(labels).isOverflow ||
        isProviderSizeRefusal(message)
    )
        return false;
    const http = status ?? plainTextLeadingStatus(message);
    if (NON_TRANSIENT_PATTERN.test(labels.toLowerCase())) return false;
    if (http !== undefined) {
        if (TRANSIENT_HTTP_STATUSES.has(http)) return true;
        if (http < 500) return false;
    }
    if (TRANSIENT_PROVIDER_WORDS.test(labels)) return true;
    return (
        http === undefined &&
        !NON_TRANSIENT_PATTERN.test(message.toLowerCase()) &&
        TRANSIENT_PROVIDER_WORDS.test(message)
    );
}
