import { spyOn } from "bun:test";
import type { Database } from "../../../shared/sqlite";
import * as collections from "../storage-session-collections";

/** Fail the replay envelope's compare-and-swap without affecting other writes on the handle. */
export function withLostReplayCas<T>(
    db: Database,
    run: () => T,
    kind: "lost" | "busy" = "lost",
): T {
    const update = collections.updateSessionMetaCollection;
    const fault = spyOn(collections, "updateSessionMetaCollection").mockImplementation(
        (...args) => {
            if (args[0] !== db || args[2] !== "trailing_blank_decisions" || !args[4])
                return update(...args);
            if (kind === "busy")
                throw Object.assign(new Error("database is locked"), {
                    name: "SQLiteError",
                    code: "SQLITE_BUSY",
                    errno: 5,
                });
            return { changes: 0 };
        },
    );
    try {
        return run();
    } finally {
        fault.mockRestore();
    }
}
