import { sessionLog } from "./logger";
import { type Database, detectSqliteRuntime } from "./sqlite";

const RECORDED = Symbol.for("magic-context.host-sqlite-runtime-recorded");

export function recordHostSqliteRuntime(
    db: Database,
    harness: "opencode" | "opencode2" | "pi" | "omp" | "antigravity",
    write = (line: string) => sessionLog("global", line),
): void {
    const processGlobals = globalThis as Record<symbol, unknown>;
    if (processGlobals[RECORDED]) return;
    try {
        // The SQLite binding may use a system library; a runtime release cannot identify it.
        const row = db.prepare("SELECT sqlite_version() AS version").get() as
            | { version: string }
            | undefined;
        if (!row?.version) return;
        const bun = detectSqliteRuntime() === "Bun";
        const electron = !bun && process.versions.electron;
        const runtime = bun ? "Bun" : electron ? "Electron" : "Node.js";
        const version = bun ? process.versions.bun : electron || process.versions.node;
        if (!version) return;
        const binding = bun ? "bun:sqlite" : "node:sqlite";
        processGlobals[RECORDED] = true;
        write(
            `host SQLite runtime harness=${harness} sqlite=${row.version} runtime=${runtime} version=${version} binding=${binding}`,
        );
    } catch {
        // Diagnostic evidence must not prevent startup if the connection cannot answer.
    }
}
