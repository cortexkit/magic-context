/** Sessions kept at once; far more than one process opens, so only long-gone ones are forgotten. */
const MAX_HIDDEN_SESSIONS = 4096;
const hiddenSessions = new Set<string>();

/**
 * Remember a session Magic Context opened for a background run, including the
 * tasks that send their prompt without the hidden executor. It is kept until the
 * session is deleted, because the host can still be running a tool of a run that
 * was stopped.
 */
export function rememberHiddenSession(sessionID: string): void {
    hiddenSessions.add(sessionID);
    if (hiddenSessions.size <= MAX_HIDDEN_SESSIONS) return;
    const oldest = hiddenSessions.values().next().value;
    if (oldest !== undefined) hiddenSessions.delete(oldest);
}

export function forgetHiddenSession(sessionID: string): void {
    hiddenSessions.delete(sessionID);
}

export function isHiddenSession(sessionID: string): boolean {
    return hiddenSessions.has(sessionID);
}
