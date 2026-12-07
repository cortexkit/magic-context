import { isRecord } from "./record-type-guard";

interface HiddenProviderFailure {
    status?: number;
    retryAfterMs?: number;
    kinds: readonly string[];
    messages: readonly string[];
}

const terminalFailures = new WeakMap<Error, HiddenProviderFailure>();

function httpStatus(value: unknown): number | undefined {
    if (typeof value !== "number" && typeof value !== "string") return undefined;
    return /^[1-5]\d{2}$/.test(String(value).trim()) ? Number(value) : undefined;
}

/** Read the host error and known provider envelopes, never the surrounding session row. */
export function hiddenProviderFailure(...values: unknown[]): HiddenProviderFailure {
    const kinds = new Set<string>();
    const messages = new Set<string>();
    const seen = new Set<unknown>();
    const pending = values;
    let status: number | undefined;
    let retryAfterMs: number | undefined;
    let records = 0;
    while (pending.length > 0 && records < 16) {
        const error = pending.shift();
        if (error == null || seen.has(error)) continue;
        seen.add(error);
        if (typeof error === "string") {
            if (error.trimStart().startsWith("{")) {
                try {
                    pending.push(JSON.parse(error));
                    continue;
                } catch {
                    // This is a plain provider message, not an error envelope.
                }
            }
            if (error) messages.add(error);
            continue;
        }
        if (!isRecord(error)) continue;
        records++;
        status ??=
            httpStatus(error.statusCode) ??
            httpStatus(error.status) ??
            httpStatus(error.status_code) ??
            httpStatus(error.code);
        if (typeof error.retryAfterMs === "number" && Number.isFinite(error.retryAfterMs)) {
            retryAfterMs ??= error.retryAfterMs;
        }
        for (const kind of [error.type, error.name, error.code, error._tag]) {
            if (typeof kind === "string" && /^[a-z][a-z\d_.-]*$/i.test(kind)) kinds.add(kind);
        }
        if (typeof error.message === "string" && error.message) messages.add(error.message);
        // OpenCode 2 terminal errors carry the original provider envelope in response.body.
        pending.push(error.error, error.data, error.responseBody, error.body, error.cause);
        if (isRecord(error.response)) pending.push(error.response.body);
    }
    return { status, retryAfterMs, kinds: [...kinds], messages: [...messages] };
}

/** Keep useful provider detail in diagnostics without serializing IDs, timestamps or request data. */
export function hiddenProviderDetail({ kinds, messages }: HiddenProviderFailure): string {
    return [...kinds, ...messages.slice(0, 1)].join(": ");
}

/** Attach policy inputs without changing the exception class, cause or recorded reason. */
export function withHiddenTerminalFailure<T extends Error>(
    error: T,
    failure: HiddenProviderFailure,
): T {
    terminalFailures.set(error, failure);
    return error;
}

export function hiddenTerminalFailure(error: unknown): HiddenProviderFailure | undefined {
    return error instanceof Error ? terminalFailures.get(error) : undefined;
}

export function hiddenTerminalFailureLogFields(error: unknown): string {
    const facts = hiddenTerminalFailure(error);
    if (!facts) return "";
    const { status, retryAfterMs } = facts;
    return `${status === undefined ? "" : ` status=${status}`}${retryAfterMs === undefined ? "" : ` retry_after_ms=${retryAfterMs}`}`;
}
