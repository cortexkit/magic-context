import { flatInlineMedia } from "../../hooks/magic-context/image-token-estimate";
import {
    isProviderSizeRefusal,
    type ProviderRefusalCounts,
    type ProviderRefusalPass,
    pushRefusalFields,
} from "../../hooks/magic-context/provider-refusal-count";
import { estimateTokens } from "../../hooks/magic-context/read-session-formatting";
import { isRecord } from "../../shared/record-type-guard";

type HttpRequest = {
    sessionID: string;
    model: { providerID: string; id: string };
    request: Request;
};

type Attempt = {
    sessionID: string;
    model: string;
    pass: ProviderRefusalPass;
    body?: ReturnType<Request["clone"]>;
    detachAbort?: () => void;
};

export class V2HttpRefusalCounts {
    private readonly requests = new WeakMap<Request, Attempt>();
    private readonly associated = new WeakSet<Request>();
    private readonly inFlight = new Map<string, Request>();

    constructor(private readonly counts: ProviderRefusalCounts) {}

    capture({ sessionID, model, request }: HttpRequest): void {
        const pass = this.counts.latest(sessionID);
        if (!pass) return;
        this.release(sessionID);
        this.associated.add(request);
        if (request.signal.aborted) return;
        const attempt: Attempt = { sessionID, model: `${model.providerID}/${model.id}`, pass };
        this.requests.set(request, attempt);
        this.inFlight.set(sessionID, request);
        const abort = () => this.releaseNonSizeAttempt(request);
        request.signal.addEventListener("abort", abort, { once: true });
        attempt.detachAbort = () => request.signal.removeEventListener("abort", abort);
        try {
            // The sent request's stream may be consumed by the time its reply arrives.
            attempt.body = request.clone();
        } catch {
            // An associated request with no readable body cannot supply a count.
        }
    }

    /** True when this response has an associated request, even if it cannot be counted. */
    async observe(
        draft: HttpRequest & { response: Response },
        errorBody: string,
    ): Promise<boolean> {
        const attempt = this.detach(draft.request);
        if (!attempt) {
            if (draft.response.ok) this.accept(draft.sessionID);
            return this.associated.has(draft.request);
        }
        const model = `${draft.model.providerID}/${draft.model.id}`;
        if (draft.sessionID !== attempt.sessionID || model !== attempt.model) {
            cancelBody(attempt);
            return true;
        }
        if (draft.response.ok) {
            cancelBody(attempt);
            this.accept(draft.sessionID);
            return true;
        }
        if (!isProviderSizeRefusal({ status: draft.response.status, responseBody: errorBody })) {
            this.counts.discardPreparation(attempt.sessionID, attempt.pass);
            cancelBody(attempt);
            return true;
        }
        // A separate failure event must not substitute a draft
        // when the associated wire request cannot be measured.
        this.counts.discardDraft(attempt.sessionID, attempt.pass);
        try {
            const body = await attempt.body?.json();
            const tokens = countFullRequest(body);
            if (tokens !== undefined)
                this.counts.refusal(attempt.sessionID, attempt.model, attempt.pass, tokens);
        } catch {
            // A non-JSON or opaque request gives no input total to the planner.
        } finally {
            cancelBody(attempt);
            // Armed or not, the request's outcome is known: let its history snapshot go.
            this.counts.discardPreparation(attempt.sessionID, attempt.pass);
        }
        return true;
    }

    accept(sessionID: string): void {
        this.counts.forget(sessionID);
        this.release(sessionID);
    }

    endRun(sessionID: string): void {
        // The reply hook may still be reading the provider's error body. Keep
        // this request's clone, not a later request's, until the grace expires.
        const request = this.inFlight.get(sessionID);
        this.counts.endRun(sessionID, () => {
            if (request) this.discard(request);
        });
    }

    release(sessionID: string, nonSizeFailure = false): void {
        const request = this.inFlight.get(sessionID);
        if (!request) return;
        if (nonSizeFailure) this.releaseNonSizeAttempt(request);
        else this.discard(request);
    }

    dispose(): void {
        for (const request of this.inFlight.values()) this.discard(request);
    }

    private detach(request: Request): Attempt | undefined {
        const attempt = this.requests.get(request);
        if (!attempt) return;
        this.requests.delete(request);
        if (this.inFlight.get(attempt.sessionID) === request)
            this.inFlight.delete(attempt.sessionID);
        attempt.detachAbort?.();
        return attempt;
    }

    private discard(request: Request): void {
        const attempt = this.detach(request);
        if (!attempt) return;
        cancelBody(attempt);
    }

    releaseNonSizeAttempt(request: Request): void {
        const attempt = this.detach(request);
        if (!attempt) return;
        this.counts.discardPreparation(attempt.sessionID, attempt.pass);
        cancelBody(attempt);
    }
}

function cancelBody(attempt: Attempt | undefined): void {
    const body = attempt?.body?.body;
    if (body && !body.locked) void body.cancel().catch(() => {});
}

/**
 * One OpenCode 2 draft message as the host hands it to the context hook, after
 * checkpoint restoration. Strings and the tool input and result objects are held
 * by reference: the transform renders new messages and parts for the request
 * and does not mutate the host's. Media keeps its source reference and type;
 * its bytes are read only if a refusal arms.
 */
export function readOpenCode2RefusalMessage(
    message: { role?: unknown; content: ReadonlyArray<Record<string, unknown>> },
    values: unknown[],
): void {
    values.push(message.role);
    for (const part of message.content) {
        switch (part.type) {
            case "text":
            case "reasoning":
                values.push(part.type, part.text);
                break;
            case "tool-call":
                values.push("tool-call", part.name, part.input);
                break;
            case "tool-result":
                values.push("tool-result", part.name, part.result);
                break;
            case "media": {
                const flat = flatInlineMedia(part);
                if (flat) {
                    values.push("media", "base64", flat.mediaType, flat.data, undefined);
                    break;
                }
                const media = isRecord(part.media) ? part.media : {};
                const source = isRecord(media.source) ? media.source : {};
                values.push("media", source.type, source.mediaType, source.data, source.url);
                break;
            }
            default:
                pushRefusalFields(part, values);
        }
    }
}

function countFullRequest(body: unknown): number | undefined {
    if (!body || typeof body !== "object") return;
    const request = body as Record<string, unknown>;
    // Implicit server-side history is not part of this body. There is no
    // complete local count of a continuation or a retrieval by reference.
    if (request.previous_response_id || request.conversation || request.cachedContent) return;
    const transcript = request.messages ?? request.input ?? request.contents;
    if (!Array.isArray(transcript)) return;
    if (request.tools !== undefined && !Array.isArray(request.tools)) return;
    let images = 0;
    const text = JSON.stringify(
        {
            transcript,
            system: request.system ?? request.instructions ?? request.systemInstruction,
            tools: request.tools,
        },
        (_key, value: unknown) => {
            if (!isRecord(value)) return value;
            const tokens = httpImageTokens(value);
            if (tokens === undefined) return value;
            images += tokens;
            // Keep the surrounding message framing but never tokenize image bytes.
            return null;
        },
    );
    return estimateTokens(text) + images;
}

function httpImageTokens(part: Record<string, unknown>): number | undefined {
    // Anthropic Messages, OpenAI Completions/Responses, and Gemini Contents
    // carry the same image pixels in different JSON envelopes.
    if (part.type === "image" && isRecord(part.source)) {
        const source = part.source;
        if (
            source.type === "base64" &&
            typeof source.media_type === "string" &&
            typeof source.data === "string"
        )
            return estimateImageTokensFromBase64(source.media_type, source.data);
        if (source.type === "url" && typeof source.url === "string")
            return estimateImageTokensFromDataUrl(source.url);
    }
    if (part.type === "image_url" || part.type === "input_image") {
        const url = isRecord(part.image_url) ? part.image_url.url : part.image_url;
        if (typeof url === "string") return estimateImageTokensFromDataUrl(url);
    }
    const inline = part.inlineData ?? part.inline_data;
    if (isRecord(inline)) {
        const mime = inline.mimeType ?? inline.mime_type;
        if (
            typeof mime === "string" &&
            mime.startsWith("image/") &&
            typeof inline.data === "string"
        )
            return estimateImageTokensFromBase64(mime, inline.data);
    }
}

import {
    estimateImageTokensFromBase64,
    estimateImageTokensFromDataUrl,
} from "../../hooks/magic-context/image-token-estimate";
