import { describeAssistantError } from "./assistant-message-extractor";
import { log } from "./logger";
import { isRecord } from "./record-type-guard";
import { sanitizeDiagnosticText } from "./redaction";

const MAX_LOGGED_ERROR_LENGTH = 300;

/**
 * The answer inside an OpenCode client response, or `fallback` when there is none.
 *
 * Some versions of the client library wrap the answer as `{ data, error }`,
 * others return it directly. The answer is handed on as it came: nothing checks
 * that it has the type the caller expects.
 *
 * It never throws. The callers are background runs, where an exception would be
 * reported as a failed run.
 */
export function unwrapSdkAnswer<TAnswer>(response: unknown, fallback: TAnswer): TAnswer {
    if (response === null || response === undefined) return fallback;
    if (!isRecord(response)) return response as TAnswer;

    if (response.data !== null && response.data !== undefined) return response.data as TAnswer;
    if (response.error !== null && response.error !== undefined) {
        // The caller only sees "no answer", so this line is the one trace of the reason.
        log(
            `[magic-context] OpenCode request failed, continuing without its answer: ${shortErrorText(response.error)}`,
        );
        return fallback;
    }
    return "data" in response ? fallback : (response as TAnswer);
}

function shortErrorText(error: unknown): string {
    try {
        return sanitizeDiagnosticText(describeAssistantError(error))
            .replace(/\s+/g, " ")
            .slice(0, MAX_LOGGED_ERROR_LENGTH);
    } catch {
        // For example an error object that contains itself has no JSON form.
        return "unreadable error";
    }
}
