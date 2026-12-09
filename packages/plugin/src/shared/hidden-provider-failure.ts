import { isRecord } from "./record-type-guard";

interface HiddenProviderFailure {
    status?: number;
    retryAfterMs?: number;
    kinds: readonly string[];
    texts: readonly string[];
    fields: readonly string[];
    messages: readonly string[];
    detail: string;
}

const terminalFailures = new WeakMap<Error, HiddenProviderFailure>();
const MAX_ERROR_RECORDS = 16;

function httpStatus(value: unknown): number | undefined {
    if (typeof value !== "number" && typeof value !== "string") return undefined;
    return /^[1-5]\d{2}$/.test(String(value).trim()) ? Number(value) : undefined;
}

function providerDiagnostics(values: unknown[]) {
    const kinds = new Set<string>();
    const messages = new Set<string>();
    const seen = new Set<unknown>();
    const pending = [...values];
    let retryAfterMs: number | undefined;
    let records = 0;
    while (pending.length > 0 && records < MAX_ERROR_RECORDS) {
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
    const message = messages.values().next().value;
    const detail = message ? [...kinds, message].join(": ") : [...kinds].join(": ");
    return { retryAfterMs, messages: [...messages], detail };
}

function decodeProviderText(text: string): unknown {
    let value: unknown = text;
    for (let layers = 0; layers < MAX_ERROR_RECORDS; layers++) {
        if (typeof value !== "string" || !/^\s*[[{"]/.test(value)) break;
        try {
            value = JSON.parse(value);
        } catch {
            break;
        }
    }
    return value;
}

/** Read the attached provider error, never the surrounding session row. */
export function hiddenProviderFailure(...values: unknown[]): HiddenProviderFailure {
    // Policy needs all provider wording, but display, model suggestions and
    // child retirement still use the messages from known error envelopes.
    const diagnostics = providerDiagnostics(values);
    const kinds = new Set<string>();
    const texts = new Set<string>();
    const fields = new Set<string>();
    const seen = new Set<unknown>();
    const pending = [...values];
    let status: number | undefined;
    let records = 0;
    for (const value of pending) {
        if (value == null || seen.has(value)) continue;
        seen.add(value);
        // A JSON string is an encoding of the same value, not another level
        // of nesting. Decode before looking for a status at this level.
        const error = typeof value === "string" ? decodeProviderText(value) : value;
        if (typeof error === "string") {
            if (error) texts.add(error);
            continue;
        }
        if (error === null || typeof error !== "object" || records >= MAX_ERROR_RECORDS) continue;
        records++;
        if (Array.isArray(error)) {
            for (const value of error) pending.push(value);
            continue;
        }
        if (!isRecord(error)) continue;
        status ??=
            httpStatus(error.statusCode) ??
            httpStatus(error.status) ??
            httpStatus(error.status_code) ??
            httpStatus(error.code);
        for (const kind of [error.type, error.name, error.code, error._tag]) {
            if (typeof kind === "string" && /^[a-z][a-z\d_.-]*$/i.test(kind)) kinds.add(kind);
        }
        if (error instanceof Error) pending.push(error.message, error.cause);
        for (const [field, value] of Object.entries(error)) {
            fields.add(field);
            pending.push(value);
        }
    }
    return { ...diagnostics, status, kinds: [...kinds], texts: [...texts], fields: [...fields] };
}

/** Keep useful provider detail in diagnostics without serializing IDs, timestamps or request data. */
export function hiddenProviderDetail({ detail }: HiddenProviderFailure): string {
    return detail;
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
