import { sessionLog } from "../../shared/logger";
import type { V2Context } from "./types";

/**
 * Cache the directory the host bound a session to, looked up once per session.
 *
 * On OpenCode 1 the shared transform asks the SDK client for this and records
 * the session-to-project binding (`session_projects`) only when the host
 * answered. OpenCode 2 gives plugins no SDK client, so without this lookup the
 * transform always fell back to the launch directory, never recorded a binding,
 * and the Dashboard found no project for any OpenCode 2 session. The session's
 * directory is fixed at creation, so one successful answer is kept for the
 * session's lifetime; a failed lookup is retried on the next pass.
 */
export async function cacheV2SessionDirectory(
    session: Pick<V2Context["session"], "get">,
    sessionID: string,
    directories: Map<string, string>,
): Promise<void> {
    if (directories.has(sessionID)) return;
    try {
        const directory = (await session.get({ sessionID }))?.location?.directory;
        if (typeof directory === "string" && directory.length > 0) {
            directories.set(sessionID, directory);
        }
    } catch (error) {
        sessionLog(
            sessionID,
            "v2 session directory lookup failed; using the launch directory:",
            error,
        );
    }
}
