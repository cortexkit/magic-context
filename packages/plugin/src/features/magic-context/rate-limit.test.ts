import { expect, it } from "bun:test";
import { detectOverflow, isProviderRateLimit } from "./overflow-detection";

/** Reference classifier used by OpenCode 2 in v0.49.91. */
function oldIsRateLimit(error: unknown): boolean {
    const pending = [error];
    const seen = new Set<unknown>();
    for (let i = 0; pending.length && i < 16; i++) {
        const value = pending.shift();
        if (seen.has(value)) continue;
        seen.add(value);
        if (typeof value === "string") {
            try {
                pending.push(JSON.parse(value));
            } catch {
                /* Plain messages have no structured status. */
            }
        } else if (value && typeof value === "object") {
            const p = value as Record<string, unknown>;
            if (
                p.status === 429 ||
                p.statusCode === 429 ||
                [p.type, p.name, p.code, p._tag].some(
                    (tag) => typeof tag === "string" && /rate[_ .-]?limit|throttl/i.test(tag),
                )
            )
                return true;
            pending.push(p.data, p.error, p.cause);
        }
    }
    return false;
}

/** OpenCode's APIError: the provider body is a string under data.responseBody. */
function apiError(statusCode: number, message: string, body: unknown) {
    return {
        name: "APIError",
        data: {
            message,
            statusCode,
            isRetryable: statusCode === 429 || statusCode >= 500,
            responseBody: typeof body === "string" ? body : JSON.stringify(body),
        },
    };
}

const shapes: Record<string, unknown> = {
    anthropicPromptTooLong: apiError(400, "prompt is too long: 210000 tokens > 200000 maximum", {
        type: "error",
        error: {
            type: "invalid_request_error",
            message: "prompt is too long: 210000 tokens > 200000 maximum",
        },
    }),
    anthropicRateLimit: apiError(
        429,
        "This request would exceed the rate limit for your organization of 400,000 input tokens per minute.",
        {
            type: "error",
            error: {
                type: "rate_limit_error",
                message:
                    "This request would exceed the rate limit for your organization of 400,000 input tokens per minute.",
            },
        },
    ),
    anthropic413RequestTooLarge: apiError(413, "Request exceeds the maximum size", {
        type: "error",
        error: { type: "request_too_large", message: "Request exceeds the maximum size" },
    }),
    openaiContextLength: apiError(
        400,
        "This model's maximum context length is 128000 tokens. However, your messages resulted in 130512 tokens.",
        {
            error: {
                message:
                    "This model's maximum context length is 128000 tokens. However, your messages resulted in 130512 tokens.",
                type: "invalid_request_error",
                param: "messages",
                code: "context_length_exceeded",
            },
        },
    ),
    openaiTpm429: apiError(
        429,
        "Request too large for gpt-4o in organization org-x on tokens per min (TPM): Limit 30000, Requested 45000.",
        {
            error: {
                message:
                    "Request too large for gpt-4o in organization org-x on tokens per min (TPM): Limit 30000, Requested 45000.",
                type: "tokens",
                param: null,
                code: "rate_limit_exceeded",
            },
        },
    ),
    googleInputTokens: apiError(
        400,
        "The input token count (1100000) exceeds the maximum number of tokens allowed (1048576).",
        {
            error: {
                code: 400,
                message:
                    "The input token count (1100000) exceeds the maximum number of tokens allowed (1048576).",
                status: "INVALID_ARGUMENT",
            },
        },
    ),
    googleQuota429: apiError(429, "Resource has been exhausted (e.g. check quota).", {
        error: {
            code: 429,
            message: "Resource has been exhausted (e.g. check quota).",
            status: "RESOURCE_EXHAUSTED",
        },
    }),
    openrouterContext: apiError(
        400,
        "This endpoint's maximum context length is 200000 tokens. However, you requested about 251234 tokens.",
        {
            error: {
                message:
                    "This endpoint's maximum context length is 200000 tokens. However, you requested about 251234 tokens.",
                code: 400,
            },
        },
    ),
    openrouterUpstreamRateLimitedAs400: apiError(400, "Provider returned error", {
        error: {
            message: "Provider returned error",
            code: 400,
            metadata: {
                raw: JSON.stringify({
                    type: "error",
                    error: { type: "rate_limit_error", message: "prompt is too long" },
                }),
                provider_name: "Anthropic",
            },
        },
    }),
    gateway413Html: apiError(
        413,
        "Request Entity Too Large",
        "<html><head><title>413 Request Entity Too Large</title></head><body>nginx</body></html>",
    ),
    groq413Tpm: apiError(
        413,
        "Request too large for model `llama-3.3-70b-versatile` on tokens per minute (TPM): Limit 12000, Requested 23955, please reduce your message size and try again.",
        {
            error: {
                message:
                    "Request too large for model `llama-3.3-70b-versatile` on tokens per minute (TPM): Limit 12000, Requested 23955, please reduce your message size and try again.",
                type: "tokens",
                code: "rate_limit_exceeded",
            },
        },
    ),
    litellmContextWindow400: apiError(
        400,
        "litellm.ContextWindowExceededError: litellm.BadRequestError: This model's maximum context length is 128000 tokens.",
        {
            error: {
                message:
                    "litellm.ContextWindowExceededError: litellm.BadRequestError: This model's maximum context length is 128000 tokens.",
                type: null,
                param: null,
                code: "400",
            },
        },
    ),
};

it.each(Object.entries(shapes))("keeps the v0.49.91 recovery decision for %s", (_name, error) => {
    const overflow = detectOverflow(error).isOverflow;
    expect(overflow && !isProviderRateLimit(error)).toBe(overflow && !oldIsRateLimit(error));
});

it("recognizes a 429 five cause links deep despite empty envelope slots", () => {
    let error: Record<string, unknown> = { statusCode: 429 };
    for (let depth = 0; depth < 5; depth++) error = { name: "Error", cause: error };
    expect(oldIsRateLimit(error)).toBe(true);
    expect(isProviderRateLimit(error)).toBe(true);
});

it("recognizes the Groq tokens-per-minute limit from a body-only rate-limit code", () => {
    expect(oldIsRateLimit(shapes.groq413Tpm)).toBe(false);
    expect(isProviderRateLimit(shapes.groq413Tpm)).toBe(true);
});

it("a proxy throttling code takes precedence over its overflow wording", () => {
    // A request rejected for rate would still be rejected after a summary.
    const error = apiError(400, "prompt is too long: 210000 tokens > 200000 maximum", {
        error: {
            type: "throttling_or_upstream_error",
            message: "prompt is too long: 210000 tokens > 200000 maximum",
        },
    });
    expect(detectOverflow(error).isOverflow).toBe(true);
    expect(oldIsRateLimit(error)).toBe(false);
    expect(isProviderRateLimit(error)).toBe(true);
});
