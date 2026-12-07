export interface FailureCase {
    name: string;
    error: unknown;
    retry?: true;
    overflow?: true;
    reason?: string;
    cooldownMs?: number;
    suggestion?: string;
    plain?: true;
}

const provider = (status: number | string, message: string, extra = {}) => ({
    type: "provider.error",
    status,
    message,
    ...extra,
});

const response = (error: object) => ({ response: { body: JSON.stringify({ error }) } });

const refusal = (message: string, extra = {}, status = 400) =>
    provider(status, message, { type: "provider.invalid-request", ...extra });

// Freeze the decisions independently of the classifiers. Unknown statuses need
// provider wording, whereas only a few statuses are sufficient on their own.
export const failureCases: FailureCase[] = [
    {
        name: "429 with retry-after",
        error: provider(429, "Rate limit reached for requests", {
            type: "provider.rate-limit",
            retryAfterMs: 120_000,
            ...response({ type: "requests", code: "rate_limit_exceeded" }),
        }),
        retry: true,
        cooldownMs: 120_000,
    },
    {
        name: "429 without retry-after",
        error: provider(429, "Rate limit reached for requests"),
        retry: true,
    },
    {
        name: "429 Anthropic rate limit",
        error: provider(
            429,
            "Number of request tokens has exceeded your per-minute rate limit",
            response({ type: "rate_limit_error" }),
        ),
        retry: true,
        reason: "rate_limit_error",
    },
    {
        name: "429 quota",
        error: provider(
            429,
            "You exceeded your current quota, please check your plan and billing details.",
            response({ code: "insufficient_quota" }),
        ),
        retry: true,
        reason: "insufficient_quota",
    },
    {
        name: "500 server_error",
        error: provider(
            500,
            "The server had an error while processing your request.",
            response({ type: "server_error" }),
        ),
        retry: true,
        reason: "server_error",
    },
    { name: "500 overload wording", error: provider(500, "Overloaded"), retry: true },
    {
        name: "502 bad gateway",
        error: provider(502, "Bad Gateway", { response: { body: "<html>502 Bad Gateway</html>" } }),
        retry: true,
    },
    {
        name: "503 with retry-after",
        error: provider(503, "Service Unavailable", {
            type: "provider.overloaded",
            retryAfterMs: 190_000,
        }),
        retry: true,
        cooldownMs: 190_000,
    },
    {
        name: "503 without retry-after",
        error: provider(503, "The provider refused this attempt."),
        retry: true,
    },
    {
        name: "padded provider status",
        error: provider(" 503", "The provider refused this attempt."),
        retry: true,
    },
    {
        name: "529 Anthropic overload",
        error: provider(529, "Overloaded", {
            type: "provider.overloaded",
            ...response({ type: "overloaded_error" }),
        }),
        retry: true,
        reason: "overloaded_error",
    },
    { name: "529 overload wording", error: provider(529, "Overloaded"), retry: true },
    {
        name: "520 timeout wording",
        error: provider(520, "Web server returned an unknown error: upstream connect timeout"),
        retry: true,
    },
    { name: "504 Gateway Timeout", error: provider(504, "Gateway Timeout"), retry: true },
    { name: "504 without transient wording", error: provider(504, "upstream error") },
    { name: "408 Request Timeout", error: provider(408, "Request Timeout"), retry: true },
    { name: "408 without transient wording", error: provider(408, "upstream error") },
    {
        name: "400 Anthropic long prompt",
        error: refusal(
            "prompt is too long: 210000 tokens > 200000 maximum",
            response({ type: "invalid_request_error" }),
        ),
        overflow: true,
        reason: "invalid_request_error",
    },
    {
        name: "400 OpenAI Chat context length",
        error: refusal(
            "This model's maximum context length is 128000 tokens. However, your messages resulted in 130512 tokens.",
            response({ type: "invalid_request_error", code: "context_length_exceeded" }),
        ),
        overflow: true,
        reason: "context_length_exceeded",
    },
    {
        name: "400 OpenAI Responses context window",
        error: refusal(
            "Your input exceeds the context window of this model.",
            response({ type: "invalid_request_error", code: "context_length_exceeded" }),
        ),
        overflow: true,
        reason: "context_length_exceeded",
    },
    {
        name: "400 small historian window",
        error: refusal(
            "This model's maximum context length is 16384 tokens.",
            response({ type: "context_length_exceeded" }),
        ),
        overflow: true,
        reason: "context_length_exceeded",
    },
    {
        name: "400 Google input token count",
        error: refusal(
            "The input token count (1200000) exceeds the maximum number of tokens allowed (1048576).",
            response({ code: 400, status: "INVALID_ARGUMENT" }),
        ),
        overflow: true,
    },
    {
        name: "400 OpenRouter maximum context length",
        error: refusal(
            "This endpoint's maximum context length is 131072 tokens. However, you requested about 140213 tokens (130213 of text input, 10000 in the output).",
            response({ code: 400, metadata: { provider_name: "DeepInfra" } }),
        ),
        overflow: true,
    },
    {
        name: "400 Bedrock input too long",
        error: refusal("Input is too long for requested model."),
        overflow: true,
    },
    {
        name: "400 overflow only in response body",
        error: refusal(
            "Bad Request",
            response({
                type: "invalid_request_error",
                message: "prompt is too long: 210000 tokens > 200000 maximum",
            }),
        ),
        overflow: true,
        reason: "invalid_request_error",
    },
    {
        name: "400 overflow one layer deeper in response body",
        error: refusal(
            "Bad Request",
            response({
                error: {
                    type: "invalid_request_error",
                    message: "prompt is too long: 210000 tokens > 200000 maximum",
                },
            }),
        ),
        overflow: true,
        reason: "invalid_request_error",
    },
    {
        name: "413 Request Entity Too Large",
        error: refusal("Request Entity Too Large", {}, 413),
        overflow: true,
    },
    { name: "413 Payload Too Large", error: refusal("Payload Too Large", {}, 413), overflow: true },
    {
        name: "413 cold request limit",
        error: refusal(
            "This request is too large to start a new session (limit 120000 tokens per request)",
            response({ type: "invalid_request_error", code: "cold_request_too_large" }),
            413,
        ),
        overflow: true,
        reason: "invalid_request_error",
    },
    {
        name: "401 authentication",
        error: provider(401, "invalid x-api-key", response({ type: "authentication_error" })),
        reason: "authentication_error",
    },
    {
        name: "403 permission",
        error: provider(
            403,
            "Your API key does not have permission to use the specified resource.",
            response({ type: "permission_error" }),
        ),
        reason: "permission_error",
    },
    {
        name: "402 billing",
        error: provider(
            402,
            "Insufficient credits. Add more using https://openrouter.ai/settings/credits",
            response({ code: 402 }),
        ),
    },
    {
        name: "model not found with suggestion",
        error: {
            type: "provider.error",
            name: "ProviderModelNotFoundError",
            data: {
                providerID: "mock",
                modelID: "missing",
                message: "Model not found: mock/missing. Did you mean: mock/available?",
                suggestions: ["mock/available"],
            },
        },
        reason: "model_not_found",
        suggestion: "mock/available",
    },
    {
        name: "404 unknown model",
        error: refusal(
            "The model `gpt-9` does not exist or you do not have access to it.",
            response({ type: "invalid_request_error", code: "model_not_found" }),
            404,
        ),
        reason: "invalid_request_error",
    },
    {
        name: "typed network reset",
        error: { type: "provider.error", message: "read ECONNRESET" },
        retry: true,
    },
    {
        name: "network reset code",
        error: { name: "UnknownError", message: "fetch failed", code: "ECONNRESET" },
        retry: true,
        plain: true,
    },
    {
        name: "network timeout code in prose",
        error: { name: "UnknownError", message: "connect ETIMEDOUT 10.0.0.1:443" },
        retry: true,
        plain: true,
    },
    {
        name: "untyped network failure",
        error: { name: "UnknownError", message: "fetch failed" },
        plain: true,
    },
    {
        name: "Request timed out without a status",
        error: { type: "provider.error", message: "Request timed out." },
    },
    {
        name: "400 safety filter",
        error: refusal(
            "The response was filtered due to the prompt triggering content management policy.",
            response({ type: null, code: "content_filter", status: 400 }),
        ),
        reason: "content_filter",
    },
    // These numbers are not the provider's status. They used to vote on retry
    // or overflow because the policy searched the whole diagnostic string.
    {
        name: "400 with 503 in prose",
        error: refusal("Invalid value for max_tokens: 503 is not a multiple of 8."),
    },
    { name: "400 with rate limit in prose", error: refusal("Invalid parameter rate_limit_tier.") },
    {
        name: "503 with 400 in prose",
        error: provider(503, "upstream answered 400 bad request; try again"),
        retry: true,
    },
    {
        name: "prose payload size is not HTTP 413",
        error: provider(400, "Payload size is 413 bytes"),
    },
    {
        name: "HTTP 429 in leading text",
        error: { type: "provider.error", message: "HTTP 429 Too Many Requests" },
        retry: true,
        reason: "http_429",
    },
    {
        name: "bare 400 in leading text",
        error: { type: "provider.error", message: "400 prompt is too long" },
        overflow: true,
    },
    {
        name: "output-limit marker without a length cap",
        error: { type: "output-limit" },
        plain: true,
    },
    {
        name: "aborted message",
        error: { name: "MessageAbortedError", message: "The operation was aborted." },
        plain: true,
    },
    { name: "no error object", error: undefined, plain: true },
];
