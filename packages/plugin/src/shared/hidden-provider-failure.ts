import { isRecord } from "./record-type-guard";

interface HiddenProviderFailure {
    status?: number;
    kinds: readonly string[];
    message?: string;
}

function httpStatus(value: unknown): number | undefined {
    if (typeof value !== "number" && typeof value !== "string") return undefined;
    return /^[1-5]\d{2}$/.test(String(value)) ? Number(value) : undefined;
}

/** Read the host error and known provider envelopes, never the surrounding session row. */
export function hiddenProviderFailure(value: unknown): HiddenProviderFailure {
    const kinds = new Set<string>();
    const seen = new Set<unknown>();
    const pending = [value];
    let status: number | undefined;
    let message: string | undefined;
    for (let visited = 0; pending.length > 0 && visited < 16; visited++) {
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
            if (error) message ??= error;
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
        if (typeof error.message === "string" && error.message) message ??= error.message;
        // OpenCode 2 terminal errors carry the original provider envelope in response.body.
        pending.push(error.error, error.data, error.responseBody);
        if (isRecord(error.response)) pending.push(error.response.body);
    }
    return { status, kinds: [...kinds], message };
}

/** Keep useful provider detail in diagnostics without serializing IDs, timestamps or request data. */
export function hiddenProviderDetail(error: unknown): string {
    const { kinds, message } = hiddenProviderFailure(error);
    return [...kinds, message].filter(Boolean).join(": ");
}
