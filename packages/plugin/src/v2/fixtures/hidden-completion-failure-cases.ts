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

const openRouter = (status: number, raw: string, providerName: string) =>
    provider(status, "Provider returned error", {
        ...(status === 400 ? { type: "provider.invalid-request" } : {}),
        ...response({
            message: "Provider returned error",
            code: status,
            metadata: { raw, provider_name: providerName },
        }),
    });

const coldRequestCode = "cold_request_too_large";
const unitlessOverflow = "Input (140000 tokens) is longer than the model's context length (131072)";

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
    {
        name: "400 with rate limit in prose",
        error: refusal("Invalid parameter rate_limit_tier."),
        retry: true,
    },
    {
        name: "503 with a bad request veto in prose",
        error: provider(503, "upstream answered 400 bad request; try again"),
    },
    {
        name: "503 with unrelated 400 in prose",
        error: provider(503, "upstream answered in 400 milliseconds"),
        retry: true,
    },
    {
        name: "provider request id does not set retry status",
        error: provider(400, "Invalid field value", response({ request_id: "req_a429b503c" })),
    },
    {
        name: "numeric code in a quoted JSON array sets retry status",
        error: {
            type: "provider.error",
            message: "Upstream failure",
            response: {
                body: JSON.stringify({ errors: [JSON.stringify({ info: { code: 502 } })] }),
            },
        },
        retry: true,
    },
    {
        name: "outer status wins over a nested code",
        error: provider(400, "Upstream failure", response({ nested: { code: 502 } })),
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
    {
        name: "overflow wording only in body.detail",
        error: refusal("Bad Request", {
            response: {
                body: JSON.stringify({
                    detail: "prompt is too long: 210000 tokens > 200000 maximum",
                }),
            },
        }),
        overflow: true,
    },
    {
        name: "OpenRouter overflow code only in metadata.raw",
        error: openRouter(
            400,
            JSON.stringify({
                error: { code: "context_length_exceeded", message: "too many tokens" },
            }),
            "OpenAI",
        ),
        overflow: true,
        reason: "context_length_exceeded",
    },
    {
        name: "OpenRouter overflow wording only in metadata.raw",
        error: openRouter(
            400,
            JSON.stringify({
                type: "error",
                error: {
                    type: "invalid_request_error",
                    message: "prompt is too long: 210000 tokens > 200000 maximum",
                },
            }),
            "Anthropic",
        ),
        overflow: true,
        reason: "invalid_request_error",
    },
    {
        name: "524 timeout word only in metadata.raw",
        error: openRouter(524, "upstream request timeout", "DeepInfra"),
        retry: true,
    },
    {
        name: "504 timeout word only in an HTML body",
        error: provider(504, "upstream error", {
            response: {
                body: "<html><h1>504 Gateway Time-out</h1><p>The server didn't respond in time: timeout</p></html>",
            },
        }),
        retry: true,
    },
    {
        name: "529 overloaded only in body.detail",
        error: provider(529, "upstream error", {
            response: { body: JSON.stringify({ detail: "model overloaded" }) },
        }),
        retry: true,
    },
    {
        name: "OpenRouter 529 overload only in metadata.raw",
        error: openRouter(
            529,
            JSON.stringify({
                type: "error",
                error: { type: "overloaded_error", message: "Overloaded" },
            }),
            "Anthropic",
        ),
        retry: true,
        reason: "overloaded_error",
    },
    {
        name: "503 with unauthorized in body message",
        error: provider(
            503,
            "Service Unavailable",
            response({ message: "upstream unauthorized by gateway" }),
        ),
    },
    {
        name: "504 Gateway Timeout with bad request in body",
        error: provider(504, "Gateway Timeout", response({ message: "bad request to upstream" })),
    },
    {
        name: "500 with authentication word in message",
        error: provider(500, "authentication service unavailable"),
    },
    {
        name: "authorization timeout without a status",
        error: { type: "provider.error", message: "authorization timeout" },
    },
    {
        name: "403 with API rate limit in prose",
        error: provider(403, "API rate limit exceeded for installation"),
        retry: true,
    },
    {
        name: "409 with overload in prose",
        error: provider(409, "The engine is currently overloaded, please try again later"),
        retry: true,
    },
    {
        name: "499 with timeout in prose",
        error: provider(499, "client closed request: upstream timeout"),
        retry: true,
    },
    {
        name: "404 with timeout in prose",
        error: provider(404, "route lookup timeout"),
        retry: true,
    },
    {
        name: "422 with rate limit in prose",
        error: provider(422, "rate limit configuration rejected"),
        retry: true,
    },
    {
        name: "terminal error named TimeoutError is not the host request timer",
        error: { name: "TimeoutError", message: "The operation timed out." },
        retry: true,
        plain: true,
    },
    { name: "504 with timed out in prose", error: provider(504, "upstream timed out") },
    {
        name: "reason includes a provider message beginning Error: 503",
        error: provider(503, "Error: 503 Service Unavailable"),
        retry: true,
        reason: "http_503",
    },
    {
        name: "reason keeps a response status and rate-limit type named in prose",
        error: {
            type: "provider.error",
            message: "upstream returned status code 429 (rate_limit_error)",
        },
        retry: true,
        reason: "http_429:rate_limit_error",
    },
    {
        name: "reason includes parenthesized status and server error",
        error: provider(500, "API error (500): server_error"),
        retry: true,
        reason: "http_500:server_error",
    },
    {
        name: "reason includes HTTP 404 and model-not-found wording",
        error: { type: "provider.error", message: "HTTP status 404: model not found" },
        reason: "http_404:model_not_found",
    },
    {
        name: "reason retains both quota type and named quota code",
        error: provider(429, "error code: insufficient_quota", { type: "provider.rate-limit" }),
        retry: true,
        reason: "insufficient_quota:code_insufficient_quota",
    },
    {
        name: "requests per minute count does not become an HTTP reason",
        error: { type: "provider.error", message: "100 requests per minute exceeded" },
    },
    {
        name: "token count does not become an HTTP reason beside the error kind",
        error: { type: "error", message: "400 tokens requested, 200 allowed" },
        plain: true,
    },
    {
        name: "reason uses the known invalid-request type before model-not-found",
        error: refusal(
            "Unknown model: gpt-9",
            response({
                message: "Unknown model: gpt-9",
                type: "invalid_request_error",
                code: "model_not_found",
            }),
        ),
        reason: "invalid_request_error",
    },
    {
        name: "reason includes a named error status and upstream reset code",
        error: provider(502, "error=502 bad gateway; code=upstream_reset"),
        retry: true,
        reason: "http_502:code_upstream_reset",
    },
    {
        name: "reason retains status from quoted provider prose",
        error: provider(500, 'He said "error: 500" and code: "E42" then\nstatus: 503'),
        retry: true,
        reason: "http_500",
    },
    {
        name: "reason includes an explicitly labeled status without a status field",
        error: { type: "provider.error", message: "error: 429" },
        retry: true,
        reason: "http_429",
    },
    {
        name: "reason retains FastAPI status from body.detail",
        error: provider(503, "Service Unavailable", {
            response: { body: JSON.stringify({ detail: "upstream error: 503 from model server" }) },
        }),
        retry: true,
        reason: "http_503",
    },
    {
        name: "reason retains OpenRouter rate-limit type from metadata.raw",
        error: {
            ...openRouter(
                429,
                JSON.stringify({
                    type: "error",
                    error: { type: "rate_limit_error", message: "slow down" },
                }),
                "Anthropic",
            ),
            type: "provider.rate-limit",
        },
        retry: true,
        reason: "rate_limit_error",
    },
    {
        name: "reason recognizes the known provider type in a nested object key",
        error: refusal(
            "The response was filtered.",
            response({
                message: "The response was filtered.",
                innererror: {
                    code: "ResponsibleAIPolicyViolation",
                    content_filter_result: { hate: { filtered: true } },
                },
            }),
        ),
        reason: "content_filter",
    },
    {
        name: "reason retains the stated status and type with a different HTTP field",
        error: provider(
            500,
            "Internal error, upstream status 503",
            response({ type: "server_error", message: "Internal error, upstream status 503" }),
        ),
        retry: true,
        reason: "http_503:server_error",
    },
    {
        name: "reason does not concatenate one message with the next message's status",
        error: {
            type: "provider.error",
            message: "provider error",
            ...response({ message: "429 slow down" }),
        },
        retry: true,
    },
    {
        name: "reason recognizes the known type in body param text",
        error: refusal(
            "Bad value",
            response({ message: "Bad value", param: "invalid_request_error" }),
        ),
        reason: "invalid_request_error",
    },
    ...[400, 413].map((status) => ({
        name: `cold request code only inside a generic ${status} response body`,
        error: refusal(
            "Bad Request",
            response({
                message: "Bad Request",
                type: "invalid_request_error",
                code: coldRequestCode,
            }),
            status,
        ),
        overflow: true as const,
        reason: "invalid_request_error",
    })),
    {
        name: "cold request code at the top level without a body",
        error: refusal("request rejected", { code: coldRequestCode }, 413),
        overflow: true,
    },
    {
        name: "cold request code in a nested error object",
        error: refusal(
            "request rejected",
            { error: { code: coldRequestCode, message: "request rejected" } },
            413,
        ),
        overflow: true,
    },
    {
        name: "cold request code in data.responseBody",
        error: {
            type: "provider.invalid-request",
            name: "APIError",
            data: {
                statusCode: 413,
                message: "request rejected",
                responseBody: JSON.stringify({
                    error: { code: coldRequestCode, message: "request rejected" },
                }),
            },
        },
        overflow: true,
    },
    {
        name: "cold request code in body without a message",
        error: {
            type: "provider.invalid-request",
            status: 413,
            ...response({ code: coldRequestCode }),
        },
        overflow: true,
    },
    {
        name: "cold request code directly under body.code",
        error: refusal(
            "request rejected",
            {
                response: {
                    body: JSON.stringify({ code: coldRequestCode, message: "request rejected" }),
                },
            },
            413,
        ),
        overflow: true,
    },
    {
        name: "LiteLLM unitless overflow under HTTP 400",
        error: refusal(`litellm.BadRequestError: ${unitlessOverflow}`),
        overflow: true,
    },
    {
        name: "LiteLLM unitless overflow with status only in body code",
        error: {
            type: "provider.error",
            message: unitlessOverflow,
            ...response({ code: 400, message: unitlessOverflow }),
        },
        overflow: true,
    },
    ...[401, 500].map((status) => ({
        name: `LiteLLM size refusal wording takes precedence over HTTP ${status}`,
        error: provider(status, unitlessOverflow),
        overflow: true as const,
    })),
    {
        name: "413 for image uploads is not a context refusal",
        error: refusal("Request too large: 12 images over the limit", {}, 413),
    },
    {
        name: "413 with overflow wording only in the response body",
        error: refusal("Too Large", response({ message: "Payload exceeds limit" }), 413),
        overflow: true,
    },
    {
        name: "413 in leading status form signals overflow",
        error: { type: "provider.error", message: "413 Payload Too Large" },
        overflow: true,
    },
    {
        name: "413 quoted inside prose does not supply an overflow status",
        error: { type: "provider.error", message: "upstream said 413 Payload Too Large" },
    },
    {
        name: "overflow wording only in non-JSON body",
        error: refusal("Bad Request", {
            response: { body: "prompt is too long: 210000 tokens > 200000 maximum" },
        }),
        overflow: true,
    },
];
