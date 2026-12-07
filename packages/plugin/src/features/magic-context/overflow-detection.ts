import type { ContextLimitProvenance } from "../../shared/context-limit-provenance";
import { hiddenTerminalFailure } from "../../shared/hidden-provider-failure";
import { sessionLog } from "../../shared/logger";

/**
 * Provider-agnostic context-overflow error detection.
 *
 * When a provider rejects a request because the prompt exceeds its context
 * window, we want to react:
 *   1. Trigger emergency recovery (historian + aggressive drops) so the next
 *      turn fits.
 *   2. If the error message reveals the real context limit, persist it as a
 *      session-specific override so pressure math is accurate going forward.
 *
 * Pattern list adapted from OpenCode's `packages/opencode/src/provider/error.ts`
 * (BSD-licensed). We keep our own copy rather than importing OpenCode internals
 * so the plugin stays decoupled from OpenCode versioning.
 *
 * References:
 *   - OpenCode overflow detection (origin of patterns):
 *     https://github.com/sst/opencode/blob/main/packages/opencode/src/provider/error.ts
 *   - Adapted originally from:
 *     https://github.com/earendil-works/pi-mono/blob/main/packages/ai/src/utils/overflow.ts
 */

// Capture the whole number, including malformed grouping, so it cannot be read
// as a shorter integer. A dot can group digits only before an explicit token unit.
const TOKEN_COUNT = String.raw`(?<![\d+_-])(?:\d+(?:[,_ .\u202f]+\d+)*(?=\s*tokens?\b)|\d+(?:[,_ \u202f]+\d+)*)(?!\w|[,_\s.]+\d)`;
const ESTIMATED_REQUEST = String.raw`\bthis request has an estimated\b`;
const COLD_REQUEST_CODE = "cold_request_too_large";
const COLD_START = String.raw`\btoo large to (?:start a new session|resume)\b`;
const COLD_BATCH = String.raw`\badds about ${TOKEN_COUNT} new tokens to the session at once\b`;

function overflowPattern(strings: TemplateStringsArray, ...fragments: string[]): RegExp {
    return new RegExp(String.raw(strings, ...fragments), "i");
}

const COLD_REQUEST_LIMIT = overflowPattern`(?:${COLD_START}|${COLD_BATCH})\s*\(limit\s+(${TOKEN_COUNT})(?:\s+per request)?\s*\)`;
const GENERIC_LIMIT_EXCEEDED = /exceeds the limit of \d+/i;

/** User-supplied regex sources for provider wordings that are not built in. */
export interface ProviderErrorPatterns {
    /** Regex sources that mark any provider error as a context overflow. */
    overflow?: string[];
    /** Regex sources that mark a cold-request / new-context cap. */
    cold_request?: string[];
    /** Regex sources with one capture group for the token limit. First match wins. */
    limit?: string | string[];
    /** Regex sources with one capture group for the rejected input tokens. First match wins. */
    input?: string | string[];
}

let userOverflowPatterns: RegExp[] = [];
let userColdRequestPatterns: RegExp[] = [];
let userLimitPatterns: RegExp[] = [];
let userInputPatterns: RegExp[] = [];

function compileUserPattern(source: string, field: string): RegExp | undefined {
    try {
        const pattern = new RegExp(source, "i");
        // limit/input read the token count from the first capture group. A
        // pattern without one parses but silently loses the reported number, so
        // warn at load time instead of failing later.
        if (
            (field === "limit" || field === "input") &&
            !/(^|[^\\])\((?!\?(?:[:=!]|<[=!]))/.test(source)
        ) {
            sessionLog(
                "global",
                `overflow-detection: ${field} pattern ${JSON.stringify(source)} has no capture group; the token count cannot be read`,
            );
        }
        return pattern;
    } catch (error) {
        sessionLog(
            "global",
            `overflow-detection: ignoring invalid ${field} regex ${JSON.stringify(source)}: ${error instanceof Error ? error.message : String(error)}`,
        );
        return undefined;
    }
}

function compileUserPatterns(sources: string[] | undefined, field: string): RegExp[] {
    if (!Array.isArray(sources)) return [];
    return sources
        .map((source) => compileUserPattern(source, field))
        .filter((pattern): pattern is RegExp => pattern !== undefined);
}

function compileUserPatternList(value: string | string[] | undefined, field: string): RegExp[] {
    if (typeof value === "string") {
        const pattern = compileUserPattern(value, field);
        return pattern ? [pattern] : [];
    }
    return compileUserPatterns(value, field);
}

/** Install user-configured text fallbacks; called once when the config loads. */
export function setProviderErrorPatterns(config?: ProviderErrorPatterns): void {
    userOverflowPatterns = compileUserPatterns(config?.overflow, "overflow");
    userColdRequestPatterns = compileUserPatterns(config?.cold_request, "cold_request");
    userLimitPatterns = compileUserPatternList(config?.limit, "limit");
    userInputPatterns = compileUserPatternList(config?.input, "input");
}

/**
 * Regexes that match provider-reported context-overflow errors. Keep in sync
 * with upstream OpenCode patterns — new providers can be added here as they
 * emerge.
 */
export const OVERFLOW_PATTERNS: ReadonlyArray<RegExp> = [
    /prompt is too long/i, // Anthropic
    /input is too long for requested model/i, // Amazon Bedrock
    /exceeds the context window/i, // OpenAI (Completions + Responses API)
    /input token count.*exceeds the maximum/i, // Google Gemini
    /maximum prompt length is \d+/i, // xAI (Grok)
    /reduce the length of the messages/i, // Groq
    overflowPattern`maximum context length is ${TOKEN_COUNT} tokens?\b`, // OpenRouter, DeepSeek, vLLM
    /maximum model length is \d+/i, // vLLM
    GENERIC_LIMIT_EXCEEDED, // GitHub Copilot
    /exceeds the available context size/i, // llama.cpp server
    /greater than the context length/i, // LM Studio
    /context window exceeds limit/i, // MiniMax
    /exceeded model token limit/i, // Kimi For Coding, Moonshot
    /context[_ ]length[_ ]exceeded/i, // Generic fallback
    /request entity too large/i, // HTTP 413
    overflowPattern`context length is only ${TOKEN_COUNT} tokens?\b`, // vLLM
    /input length.*exceeds.*context length/i, // vLLM
    /\bContextWindowExceededError\b/i, // LiteLLM
    overflowPattern`\bthe input \(${TOKEN_COUNT} tokens?\) is longer than the model's context length \(${TOKEN_COUNT} tokens?\)`, // LiteLLM
    /prompt too long; exceeded (?:max )?context length/i, // Ollama explicit overflow
    overflowPattern`too large for model with ${TOKEN_COUNT} maximum context length`, // Mistral
    /model_context_window_exceeded/i, // z.ai non-standard finish_reason
    /context size has been exceeded/i, // Lemonade / llama-cpp wrappers
    /prepared prompt exceeds engine max_context/i, // Matches local-engine errors phrased as “prepared prompt exceeds engine max_context”.
    /prompt exceeds (?:the )?.{0,32}\bmax_context\b/i, // Other local engines
    overflowPattern`${COLD_START}`, // Hosted OpenAI-compatible gateways
    overflowPattern`${COLD_BATCH}`,
    overflowPattern`\b${COLD_REQUEST_CODE}\b`,
];

/**
 * Regex set for extracting the reported context limit from error messages.
 * Each pattern's first capture group is the numeric token limit.
 *
 * Not every provider reports a number. When we cannot extract one, the caller
 * still benefits from the overflow signal even without the limit.
 */
interface LimitExtractionPattern {
    pattern: RegExp;
    provenance: ContextLimitProvenance;
}

const LIMIT_EXTRACTION_PATTERNS: ReadonlyArray<LimitExtractionPattern> = [
    {
        pattern: overflowPattern`maximum prompt length is (${TOKEN_COUNT})`,
        provenance: "prompt_only",
    }, // xAI
    {
        pattern: overflowPattern`maximum context length is (${TOKEN_COUNT}) tokens?\b`,
        provenance: "combined",
    }, // OpenAI / OpenRouter / DeepSeek / vLLM
    { pattern: overflowPattern`maximum model length is (${TOKEN_COUNT})`, provenance: "combined" }, // vLLM
    {
        pattern: overflowPattern`context length is only (${TOKEN_COUNT}) tokens?\b`,
        provenance: "combined",
    }, // vLLM
    { pattern: overflowPattern`exceeds the limit of (${TOKEN_COUNT})`, provenance: "unknown" }, // GitHub Copilot
    {
        pattern: overflowPattern`too large for model with (${TOKEN_COUNT}) maximum context length`,
        provenance: "combined",
    }, // Mistral
    // Stop at the first number rather than backtracking into it or skipping to
    // an unrelated number later in the message.
    {
        pattern: overflowPattern`context size[^0-9]{0,40}(${TOKEN_COUNT})\s*tokens?\b`,
        provenance: "combined",
    }, // llama.cpp variants
    // "input length N exceeds the context length of M" — we want M (the limit),
    // NOT N (the actual prompt size). Explicit pattern keeps the fallback below
    // from greedily matching N.
    {
        pattern: overflowPattern`exceeds? the context length of (${TOKEN_COUNT})`,
        provenance: "combined",
    }, // vLLM overflow
    {
        pattern: overflowPattern`\bthe input \(${TOKEN_COUNT} tokens?\) is longer than the model's context length \((${TOKEN_COUNT}) tokens?\)`,
        provenance: "combined",
    }, // LiteLLM
    {
        pattern: overflowPattern`>\s*(${TOKEN_COUNT})\s*(?:tokens?\s*)?(?:maximum|max|limit)\b`,
        provenance: "prompt_only",
    }, // Anthropic reports the accepted input ceiling, not input plus output.
    // Gemini puts both numbers in parentheses: "input token count (N) exceeds the
    // maximum number of tokens allowed (M)". M is the input ceiling.
    {
        pattern: overflowPattern`maximum number of tokens allowed\s*\(?\s*(${TOKEN_COUNT})`,
        provenance: "prompt_only",
    }, // Google Gemini
    {
        pattern: overflowPattern`prepared prompt exceeds engine max_context\s+(${TOKEN_COUNT})`,
        provenance: "unknown",
    }, // Engine max_context limit
    {
        pattern: overflowPattern`prompt exceeds (?:the )?.{0,32}\bmax_context\s+(${TOKEN_COUNT})`,
        provenance: "unknown",
    }, // Other local engines
    {
        pattern: overflowPattern`\ballows a context of up to (${TOKEN_COUNT}) tokens?\b`,
        provenance: "combined",
    },
    // Hosted OpenAI-compatible gateways report the cap on request input, not input plus output.
    {
        pattern: COLD_REQUEST_LIMIT,
        provenance: "prompt_only",
    },
    {
        pattern: overflowPattern`(?<!${ESTIMATED_REQUEST}\s+)\bup to (${TOKEN_COUNT}) tokens?\b`,
        provenance: "unknown",
    },
    // An overflow marker may precede the estimate of the rejected request. The
    // fallback must not follow that clause to find a number that is not a limit.
    {
        pattern: overflowPattern`max(?:imum)?.*context(?:(?!${ESTIMATED_REQUEST})[^\d\r\n])*(${TOKEN_COUNT})`,
        provenance: "unknown",
    },
];

function parseTokenCount(raw: string | undefined): number | null {
    // Grouped counts use one consistent separator and exactly three digits per group.
    if (raw === undefined || !/^(?:\d+|\d{1,3}([,_ .\u202f])\d{3}(?:\1\d{3})*)$/.test(raw)) {
        return null;
    }
    const value = Number(raw.replace(/[,_ .\u202f]/g, ""));
    return Number.isSafeInteger(value) ? value : null;
}

/** Minimum plausible context limit. Anything smaller is probably a match
 *  against an unrelated number in the error (e.g., error code). Kept at 1024
 *  (NOT the [20k,3M] trusted-limit band): overflow detection honors a provider
 *  EXPLICITLY stating its limit, and real small-context models exist (4096/8192
 *  local llama.cpp) — raising this floor would discard a legitimate signal. */
const MIN_PLAUSIBLE_LIMIT = 1024;
/** Maximum plausible context limit. Anything larger is very likely a false
 *  match against a token-count field rather than a limit. */
const MAX_PLAUSIBLE_LIMIT = 10_000_000;

export interface ReportedContextLimit {
    value: number;
    provenance: ContextLimitProvenance;
}

export interface ThinkingBindingMismatchDetection {
    isBindingMismatch: boolean;
    /** Stable provider message substring used for diagnostics. */
    matchedPattern?: string;
    /**
     * Diagnostics only: the provider's path to the first rejected thinking block
     * (for example `messages.1.content.0`). It indexes the provider request array
     * after the host lowered it, not host message ids, so recovery never uses it
     * to pick a message.
     */
    failingBlockPath?: string;
    /** Diagnostics only: the provider's path to the first changed prefix position. */
    firstChangedPath?: string;
}

const THINKING_BINDING_MISMATCH_PATTERN = /bound to a different conversation/i;
const THINKING_BINDING_FAILING_PATH_PATTERN = /^\s*(messages\.\d+\.content\.\d+):/;
const THINKING_BINDING_FIRST_CHANGED_PATTERN = /first at `?(messages\.\d+\.content\.\d+)`?/;

export interface OverflowDetection {
    /** True if the error carries a known overflow signal. */
    isOverflow: boolean;
    /** Provider-reported token count for the rejected input, when present. */
    reportedInputTokens?: number;
    /** Reported context limit in tokens, if extractable from the message. */
    reportedLimit?: number;
    /** Whether the number is a prompt-only ceiling or a combined context window. */
    reportedLimitProvenance?: ContextLimitProvenance;
    /** A gateway's per-request cap cannot establish the model's capacity. */
    coldRequestCap?: true;
    /** The pattern that matched, useful for logging/diagnostics. */
    matchedPattern?: string;
}

/**
 * Extract an error message from any reasonable shape. Events from OpenCode can
 * deliver errors as strings, Error instances, or plain objects with `message`.
 */
export function extractErrorMessage(error: unknown): string {
    if (!error) return "";
    if (typeof error === "string") return error;
    // Check for nested provider-SDK shape BEFORE handling Error instances.
    // Some SDKs throw an Error subclass but ALSO attach the real error on
    // `error.error.message` (e.g., Anthropic SDK APIError). If we returned
    // `error.message` first we'd miss the real overflow message entirely.
    if (typeof error === "object") {
        const obj = error as Record<string, unknown>;
        const nested = obj.error as Record<string, unknown> | undefined;
        if (nested && typeof nested.message === "string" && nested.message.length > 0) {
            return nested.message;
        }
    }
    if (error instanceof Error) return error.message;
    if (typeof error === "object") {
        const obj = error as Record<string, unknown>;
        if (typeof obj.message === "string") return obj.message;
        // responseBody as fallback — providers sometimes put the real error
        // inside a JSON-stringified HTTP body.
        if (typeof obj.responseBody === "string") return obj.responseBody;
        // Try toString() as a last resort (captures error.name in most SDKs).
        try {
            return JSON.stringify(error);
        } catch {
            return String(error);
        }
    }
    return String(error);
}

function extractExplicitHttpStatus(error: unknown): number | undefined {
    if (!error || typeof error !== "object") return undefined;
    const seen = new Set<object>();
    const queue: object[] = [error];
    while (queue.length > 0) {
        const current = queue.shift();
        if (!current || seen.has(current)) continue;
        seen.add(current);
        const record = current as Record<string, unknown>;
        for (const key of ["status", "statusCode", "status_code"]) {
            const value = record[key];
            if (typeof value === "number") return value;
        }
        for (const value of Object.values(record)) {
            if (value && typeof value === "object") queue.push(value);
        }
    }
    return undefined;
}

function hasColdRequestEnvelopeCode(value: unknown): boolean {
    if (!value || typeof value !== "object") return false;
    const record = value as { code?: unknown; error?: { code?: unknown } };
    return record.code === COLD_REQUEST_CODE || record.error?.code === COLD_REQUEST_CODE;
}

function hasColdRequestBodyCode(body: unknown): boolean {
    if (typeof body !== "string" || !body.trimStart().startsWith("{")) return false;
    try {
        return hasColdRequestEnvelopeCode(JSON.parse(body));
    } catch {
        return false;
    }
}

function hasColdRequestCode(error: unknown): boolean {
    if (typeof error === "string") return hasColdRequestBodyCode(error);
    if (!error || typeof error !== "object") return false;
    const record = error as { response?: { body?: unknown }; data?: { responseBody?: unknown } };
    // OpenCode 2 terminal errors and OpenCode 1 events keep their HTTP bodies
    // at different paths. Do not search request data attached to an error.
    return (
        hasColdRequestEnvelopeCode(error) ||
        hasColdRequestBodyCode(record.response?.body) ||
        hasColdRequestBodyCode(record.data?.responseBody)
    );
}

/**
 * Classify Anthropic's thinking-prefix binding rejection (Claude Fable 5.1 and
 * Claude Opus 5.5). Only the stable phrase is matched; the surrounding prose
 * and SDK wrappers vary. The provider's 400 carries no message id, only
 * provider request-array paths, so the result never names a host message.
 * Source: https://platform.claude.com/docs/en/build-with-claude/preserved-thinking
 */
export function detectThinkingBindingMismatch(error: unknown): ThinkingBindingMismatchDetection {
    const message = extractErrorMessage(error);
    const explicitStatus = extractExplicitHttpStatus(error);
    if (
        (explicitStatus !== undefined && explicitStatus !== 400) ||
        !THINKING_BINDING_MISMATCH_PATTERN.test(message)
    ) {
        return { isBindingMismatch: false };
    }
    const failingBlockPath = THINKING_BINDING_FAILING_PATH_PATTERN.exec(message)?.[1];
    const firstChangedPath = THINKING_BINDING_FIRST_CHANGED_PATTERN.exec(message)?.[1];
    return {
        isBindingMismatch: true,
        matchedPattern: "bound to a different conversation",
        ...(failingBlockPath ? { failingBlockPath } : {}),
        ...(firstChangedPath ? { firstChangedPath } : {}),
    };
}

/** Distinct from prefix binding: the provider rejected edits to its active turn. */
export function detectLatestTurnThinkingMismatch(error: unknown): boolean {
    const status = extractExplicitHttpStatus(error);
    return (
        (status === undefined || status === 400) &&
        /(?:thinking|redacted_thinking)[\s\S]*latest assistant (?:message|turn)[\s\S]*cannot be modified/i.test(
            extractErrorMessage(error),
        )
    );
}

/**
 * Claude models whose signed thinking blocks Anthropic binds to the request
 * prefix, as `[family, major, minor]`. The source of truth is Anthropic's
 * preserved-thinking page
 * (https://platform.claude.com/docs/en/build-with-claude/preserved-thinking,
 * "Keeping the prefix unchanged": "On Claude 5.1 and later models, a thinking
 * block stays valid only while everything you sent before it is unchanged"),
 * plus each new model's own "What's new" page; add a row when a new Claude
 * model ships. Claude Fable 5.2 and Claude Mythos 5.2 enforce the check on
 * every account (https://platform.claude.com/docs/en/models/fable-5-2/whats-new-fable-5-2,
 * "Editing earlier turns invalidates thinking blocks on every account"), and
 * Claude Mythos 5.1 returns the 400 on every account on the Claude API.
 * Keep this list in sync with `is_prefix_bound_thinking_model` in
 * crates/mc-module/src/transform.rs.
 */
export const PREFIX_BOUND_THINKING_MODELS: ReadonlyArray<readonly [string, number, number]> = [
    ["fable", 5, 1],
    ["fable", 5, 2],
    ["mythos", 5, 1],
    ["mythos", 5, 2],
    ["opus", 5, 5],
    ["sonnet", 5, 5],
    ["haiku", 5, 5],
];

// One pattern built from the list: the family, then the version with `-`, `_`
// or `.` between parts, bounded so `sonnet-5-50` or `notsonnet-5-5` never match.
// The trailing boundary also accepts Vertex `@date` and Bedrock `:0` suffixes.
const PREFIX_BOUND_THINKING_PATTERN = new RegExp(
    `(?:^|[-_.:/])(?:${PREFIX_BOUND_THINKING_MODELS.map(
        ([family, major, minor]) => `${family}[-_.]?${major}[-_.]${minor}`,
    ).join("|")})(?:$|[-_.:/@])`,
    "i",
);

/**
 * True for a model in PREFIX_BOUND_THINKING_MODELS on any route. Accounts
 * created on or after 2026-08-31 enforce the binding on the Claude API, Vertex
 * and Bedrock, and Fable 5.2 and Mythos 5.2 enforce it on every account, so
 * neither the provider nor the account's age is considered. Proactive stripping
 * runs only when a pass already rebuilds the cached prefix: a false positive
 * costs reasoning on those passes, a false negative risks a binding 400.
 */
export function isPrefixBoundThinkingModel(
    _providerID: string | null | undefined,
    modelID: string | null | undefined,
): boolean {
    if (!modelID) return false;
    return PREFIX_BOUND_THINKING_PATTERN.test(modelID);
}

/**
 * True only for canonical Anthropic Fable 5.1 model identifiers. Binding
 * recovery uses isPrefixBoundThinkingModel instead, which covers every
 * prefix-bound model and cloud route. The variant-cache policy uses this
 * narrower check to recognize Fable 5.1, whose cached prefix was measured to
 * survive effort changes. That is a separate fact from its signed thinking
 * being bound to the bytes before it.
 */
export function isFable51ThinkingBindingModel(
    providerID: string | null | undefined,
    modelID: string | null | undefined,
): boolean {
    if (providerID?.toLowerCase() !== "anthropic" || !modelID) return false;
    return /(?:^|[-_.])fable[-_.]?5[-_.]1(?:$|[-_.])/i.test(modelID);
}

// The colon in scheme:// belongs to the URL, not a field label.
const PATH_LIKE_ERROR_RUN =
    /^(?:(?![a-z][a-z\d+.-]*:\/\/)[a-z\d_.-]+[=:])?(?:[.~]?\\?\/|\.\.\/|\\\\|[a-z]:[\\/]|[a-z][a-z\d+.-]*:\/\/.)/i;

function has413OverflowWord(message: string): boolean {
    // Skip request-dump paths like raw-http-request=/logs/magic-context/request.json,
    // but keep overflow words in compact JSON and prose like "context/prompt".
    return message
        .split(/[\s"'`,;()[\]{}<>]+/)
        .some(
            (run) => !PATH_LIKE_ERROR_RUN.test(run) && /(entity|payload|context|prompt)/i.test(run),
        );
}

/**
 * Detect whether an error represents a provider-side context-overflow
 * rejection, and optionally extract the reported limit.
 */
export function detectOverflow(error: unknown): OverflowDetection {
    const terminal = hiddenTerminalFailure(error);
    if (terminal) {
        // The wrapper has a short display message; policy also needs the status
        // and messages the provider put in the response body.
        const status =
            terminal.status ??
            terminal.texts.map(plainTextLeadingStatus).find((code) => code !== undefined);
        for (const text of [...terminal.kinds, ...terminal.texts]) {
            const result = detectOverflowText(error, text, status === 413);
            if (result.isOverflow) return result;
        }
        return { isOverflow: false };
    }
    const message = extractErrorMessage(error);
    return detectOverflowText(error, message, /\b413\b/.test(message));
}

function detectOverflowText(
    error: unknown,
    message: string,
    status413: boolean,
): OverflowDetection {
    // A 413 alone also covers non-context limits, such as image upload sizes.
    const hasStatus413 = status413 && has413OverflowWord(message);

    const matchedUserCold = userColdRequestPatterns.find((pattern) => pattern.test(message));
    const matched =
        matchedUserCold ??
        [...OVERFLOW_PATTERNS, ...userOverflowPatterns].find((pattern) => pattern.test(message));
    if (!matched && !hasStatus413 && !hasColdRequestCode(error)) {
        return unitlessLiteLLMOverflow(error, message) ?? { isOverflow: false };
    }

    const reportedLimit = matchReportedLimit(message, matchedUserCold !== undefined);
    const reportedInputTokens = parseReportedInputTokens(message);
    // A user limit pattern can match a cold-request sentence before the built-in
    // extractor. The cold classification must come from the wording itself, not
    // from whichever pattern happened to extract the number.
    const coldRequestCap = matchedUserCold !== undefined || COLD_REQUEST_LIMIT.test(message);

    return {
        isOverflow: true,
        reportedInputTokens,
        reportedLimit: reportedLimit?.value,
        reportedLimitProvenance: reportedLimit?.provenance,
        ...(coldRequestCap ? { coldRequestCap: true } : {}),
        matchedPattern: matched?.source,
    };
}

const LITELLM_UNITLESS_OVERFLOW = overflowPattern`\binput \((${TOKEN_COUNT}) tokens?\) is longer than the model's context length \((${TOKEN_COUNT})\)`;
const OVERFLOW_STATUSES: ReadonlySet<number> = new Set([400, 413]);
const AUTH_FAILURE_TYPE = /auth|permission|forbidden|unauthori[sz]ed|api[_ ]?key/i;
const AUTH_FAILURE_TEXT =
    /unauthori[sz]ed|forbidden|(?:invalid|incorrect) api key|authentication|permission denied|access denied/i;

/** LiteLLM can omit the limit's unit. Other errors can quote that same sentence. */
function unitlessLiteLLMOverflow(error: unknown, message: string): OverflowDetection | undefined {
    const match = LITELLM_UNITLESS_OVERFLOW.exec(message);
    if (!match) return undefined;
    const input = parseTokenCount(match[1]);
    const limit = parseTokenCount(match[2]);
    if (input === null || limit === null || input <= limit) return undefined;
    if (AUTH_FAILURE_TEXT.test(message)) return undefined;

    // Read statuses from error fields, not from numbers quoted in the message.
    // Follow error envelopes, not arbitrary fields that can echo request data.
    const seen = new Set<object>();
    const pending = [error];
    while (pending.length) {
        let value = pending.pop();
        if (typeof value === "string" && value.trimStart().startsWith("{")) {
            try {
                value = JSON.parse(value);
            } catch {
                continue;
            }
        }
        if (!value || typeof value !== "object" || seen.has(value)) continue;
        seen.add(value);
        const record = value as Record<string, unknown>;
        for (const key of ["status", "statusCode", "status_code"]) {
            const status = record[key];
            if (
                (typeof status === "number" ||
                    (typeof status === "string" && /^\d{3}$/.test(status))) &&
                !OVERFLOW_STATUSES.has(Number(status))
            )
                return undefined;
        }
        for (const key of ["type", "code", "name", "_tag"]) {
            const kind = record[key];
            if (typeof kind === "string" && AUTH_FAILURE_TYPE.test(kind)) return undefined;
        }
        pending.push(record.error, record.data, record.cause, record.response, record.responseBody);
        if (record.response && typeof record.response === "object") {
            pending.push((record.response as { body?: unknown }).body);
        }
    }
    return {
        isOverflow: true,
        reportedInputTokens: input,
        ...(limit >= MIN_PLAUSIBLE_LIMIT && limit <= MAX_PLAUSIBLE_LIMIT
            ? { reportedLimit: limit, reportedLimitProvenance: "combined" as const }
            : {}),
        matchedPattern: LITELLM_UNITLESS_OVERFLOW.source,
    };
}

const MEASURED_OVERFLOW_CODES = new Set([
    "context_length_exceeded",
    "model_context_window_exceeded",
    COLD_REQUEST_CODE,
]);
const MEASURED_REFUSAL_VETO_STATUSES = new Set([401, 403, 404, 408, 422, 429]);
const INTERRUPTED_REQUEST =
    /abort|cancel|network[_ .-]?error|fetch[_ .-]?(?:error|failed)|econnreset|econnrefused|etimedout|enotfound|eai_again|epipe|err_network/i;
const INTERRUPTED_REQUEST_TEXT =
    /\b(?:aborted|cancel(?:led|ed)|network error|fetch failed|failed to fetch|socket hang up|connection reset|connection refused|econnreset|econnrefused|etimedout|enotfound|eai_again|epipe)\b/i;
const MEASURED_AUTH_FAILURE_TEXT = /\b(?:missing api key|invalid credentials)\b/i;
const COPILOT_PROMPT_LIMIT = overflowPattern`\bprompt exceeds the limit of ${TOKEN_COUNT}\s+tokens?\b(?!\s+per\b)`;

export function isMeasuredRefusalStatusVeto(status: number): boolean {
    return status >= 500 || MEASURED_REFUSAL_VETO_STATUSES.has(status);
}

// The ways a plain error string can open with its HTTP status. Pi and Oh My Pi
// hand the plugin a provider failure as one string, and hosts and SDKs format the
// status differently (`429 ...`, `HTTP 429 ...`, `HTTP/1.1 429 ...`,
// `Error code: 429 - ...`). A number later in the sentence (`limit of 429
// tokens`, `413 ms`) is never read as a status.
const PLAIN_TEXT_STATUS_LEADS = [
    "", // 429
    "HTTP\\s+", // HTTP 429
    "HTTP/\\d(?:\\.\\d)?\\s+", // HTTP/1.1 429, HTTP/2 429
    "error\\s+", // Error 429
    "error:\\s*", // error: 429
    "error\\s+code:?\\s*", // Error code: 429 (OpenAI SDKs)
    "status\\s+", // status 429
    "status:\\s*", // status: 429
    "status\\s+code:?\\s*", // status code 429
];
const PLAIN_TEXT_STATUS_SPELLINGS = PLAIN_TEXT_STATUS_LEADS.map(
    (lead) =>
        // The number stands alone, in brackets or in parentheses, and ends where
        // the text ends or a separator, colon or reason phrase follows.
        new RegExp(`^\\s*${lead}(?:\\[(\\d{3})\\]|\\((\\d{3})\\)|(\\d{3}))(?=$|[\\s:,;.\\-])`, "i"),
);

/** The HTTP status a plain error string states at its start, in any spelling above. */
export function plainTextLeadingStatus(text: string): number | undefined {
    for (const spelling of PLAIN_TEXT_STATUS_SPELLINGS) {
        const match = spelling.exec(text);
        const digits = match && (match[1] ?? match[2] ?? match[3]);
        if (digits) return Number(digits);
    }
    return undefined;
}

/** Require stronger evidence before the plugin's count of the refused request can trigger tool drops. */
export function isProviderSizeRefusal(
    error: unknown,
    { trustOverflowLabel = true }: { trustOverflowLabel?: boolean } = {},
): boolean {
    if (isProviderRateLimit(error)) return false;
    let structured = false;
    let payloadTooLargeStatus = false;
    const seen = new Set<unknown>();
    const pending = [error];
    while (pending.length) {
        const value = pending.pop();
        if (value === undefined || value === null || seen.has(value)) continue;
        seen.add(value);
        if (typeof value === "string") {
            // Pi and Oh My Pi can put the status at the start of plain error text.
            const status = plainTextLeadingStatus(value);
            if (status !== undefined) {
                if (isMeasuredRefusalStatusVeto(status)) return false;
                payloadTooLargeStatus ||= status === 413;
            }
            if (value.trimStart().startsWith("{")) {
                try {
                    pending.push(JSON.parse(value));
                    continue;
                } catch {
                    // This is plain text, not an error envelope.
                }
            }
            if (hasMeasuredRefusalTextVeto(value)) return false;
            continue;
        }
        if (typeof value !== "object") continue;
        const data = value as Record<string, unknown>;
        // Google-style error envelopes put the HTTP status in `code` instead.
        const code = data.code;
        const codeStatus =
            (typeof code === "string" || typeof code === "number") &&
            /^\d{3}$/.test(String(code).trim())
                ? Number(code)
                : undefined;
        for (const candidate of [data.status, data.statusCode, data.status_code, codeStatus]) {
            const status =
                typeof candidate === "string" && /^\d{3}$/.test(candidate.trim())
                    ? Number(candidate)
                    : candidate;
            if (typeof status !== "number") continue;
            if (isMeasuredRefusalStatusVeto(status)) return false;
            payloadTooLargeStatus ||= status === 413;
        }
        for (const kind of [data.name, data._tag, data.code, data.type]) {
            if (typeof kind !== "string") continue;
            if (AUTH_FAILURE_TYPE.test(kind) || INTERRUPTED_REQUEST.test(kind)) return false;
            if (
                (trustOverflowLabel && kind === "ContextOverflowError") ||
                MEASURED_OVERFLOW_CODES.has(kind)
            )
                structured = true;
        }
        if (typeof data.message === "string" && hasMeasuredRefusalTextVeto(data.message))
            return false;
        pending.push(
            data.data,
            data.error,
            data.cause,
            data.response,
            data.responseBody,
            data.body,
        );
    }
    if (structured) return true;
    if (!detectOverflow(error).isOverflow) return false;
    if (payloadTooLargeStatus) return true;
    const message = extractErrorMessage(error);
    return (
        COPILOT_PROMPT_LIMIT.test(message) ||
        userColdRequestPatterns.some((pattern) => pattern.test(message)) ||
        userOverflowPatterns.some((pattern) => pattern.test(message)) ||
        OVERFLOW_PATTERNS.some(
            (pattern) => pattern !== GENERIC_LIMIT_EXCEEDED && pattern.test(message),
        ) ||
        unitlessLiteLLMOverflow(error, message) !== undefined
    );
}

function hasMeasuredRefusalTextVeto(message: string): boolean {
    return (
        AUTH_FAILURE_TEXT.test(message) ||
        MEASURED_AUTH_FAILURE_TEXT.test(message) ||
        INTERRUPTED_REQUEST_TEXT.test(message)
    );
}

/** A gateway cap can narrow a known input window but cannot prove a larger one. */
export function overflowLimitToStore(
    detection: OverflowDetection,
    resolveCurrentUsableWindow: () => number | undefined,
): number | undefined {
    const limit = detection.reportedLimit;
    if (limit === undefined || !detection.coldRequestCap) return limit;
    const current = resolveCurrentUsableWindow();
    return current !== undefined && Number.isFinite(current) && limit < current ? limit : undefined;
}

/** Provider retries may mention context in their error text without rejecting its size. */
export function isProviderRateLimit(error: unknown): boolean {
    const pending = [error];
    const seen = new Set<unknown>();
    for (let visited = 0; pending.length && visited < 16; ) {
        const value = pending.shift();
        if (value === undefined || value === null || value === "" || seen.has(value)) continue;
        seen.add(value);
        visited++;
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
            pending.push(p.data, p.error, p.cause, p.responseBody);
        }
    }
    return false;
}

const INPUT_EXTRACTION_PATTERNS = [
    overflowPattern`prompt is too long:\s*(${TOKEN_COUNT})`,
    overflowPattern`input token count\s*\(?\s*(${TOKEN_COUNT})`,
    overflowPattern`input length\s*(${TOKEN_COUNT})`,
    overflowPattern`prompt was\s*(${TOKEN_COUNT})`,
    overflowPattern`messages resulted in\s*(${TOKEN_COUNT})\s*tokens?\b`,
    overflowPattern`\bthe input \((${TOKEN_COUNT}) tokens?\) is longer than the model's context length \(${TOKEN_COUNT} tokens?\)`,
    overflowPattern`\(\s*(${TOKEN_COUNT})\s+in the messages,\s*${TOKEN_COUNT}\s+in the completion\s*\)`,
    overflowPattern`${ESTIMATED_REQUEST}\s+(${TOKEN_COUNT})`,
    // The cold-request wording that counts "new tokens" omits already-cached input.
    overflowPattern`\bat about (${TOKEN_COUNT}) tokens?,\s*(?:this request is|is)\s*${COLD_START}`,
];

/**
 * Extract the rejected input count (in tokens) from an error message if one
 * of the known patterns matches. Returns undefined when no plausible number
 * can be extracted. Completion tokens are not part of the input count.
 */
export function parseReportedInputTokens(message: string): number | undefined {
    if (!message) return undefined;
    const patterns =
        userInputPatterns.length > 0
            ? [...userInputPatterns, ...INPUT_EXTRACTION_PATTERNS]
            : INPUT_EXTRACTION_PATTERNS;
    for (const pattern of patterns) {
        const value = parseTokenCount(message.match(pattern)?.[1]);
        if (value !== null && value > 0) return value;
    }
    return undefined;
}

function matchReportedLimit(
    message: string,
    coldRequest = false,
): (ReportedContextLimit & { pattern: RegExp }) | undefined {
    if (!message) return undefined;
    if (userLimitPatterns.length > 0) {
        for (const pattern of userLimitPatterns) {
            const value = parseTokenCount(message.match(pattern)?.[1]);
            if (value !== null && value >= MIN_PLAUSIBLE_LIMIT && value <= MAX_PLAUSIBLE_LIMIT) {
                return {
                    value,
                    provenance: coldRequest ? "prompt_only" : "combined",
                    pattern,
                };
            }
        }
    }
    for (const { pattern, provenance } of LIMIT_EXTRACTION_PATTERNS) {
        const value = parseTokenCount(message.match(pattern)?.[1]);
        if (value === null || value < MIN_PLAUSIBLE_LIMIT || value > MAX_PLAUSIBLE_LIMIT) continue;
        return { value, provenance, pattern };
    }
    return undefined;
}

export function parseReportedLimit(message: string): ReportedContextLimit | undefined {
    const match = matchReportedLimit(message);
    return match && { value: match.value, provenance: match.provenance };
}
