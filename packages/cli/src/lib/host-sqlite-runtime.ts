import { statSync } from "node:fs";
import { type LogFileInspection, type LogHarness, parseLogLine, readLogLines } from "./log-lines";

const HOST_NAME: Record<LogHarness, string> = {
    opencode: "OpenCode 1",
    opencode2: "OpenCode 2",
    pi: "Pi",
    omp: "Oh My Pi",
};

export interface HostSqliteLogSource {
    harness: LogHarness;
    binaryPath: string;
    files: readonly Pick<LogFileInspection, "path" | "exists">[];
}

export function checkHostSqliteRuntimes(
    hosts: readonly HostSqliteLogSource[],
): Array<{ status: "warn" | "info"; message: string }> {
    const results: Array<{ status: "warn" | "info"; message: string }> = [];
    for (const host of hosts) {
        const name = HOST_NAME[host.harness];
        const sqlite = latestHostSqliteVersion(host);
        if (!sqlite) {
            results.push({
                status: "info",
                message: `SQLite version of ${name} not known yet; start it once`,
            });
        } else if (isAffectedWalResetVersion(sqlite)) {
            results.push({
                status: "warn",
                message: `${name} uses SQLite ${sqlite}, which can corrupt a database with concurrent WAL writers; update ${name} or its runtime to get SQLite 3.51.3 or later.`,
            });
        }
    }
    return results;
}

function isAffectedWalResetVersion(sqlite: string): boolean {
    // https://sqlite.org/wal.html#the_wal_reset_bug: "from 3.7.0 (2010-07-21) through
    // 3.51.2 (2026-01-09). It is fixed in version 3.51.3 (2026-03-13) and later."
    // "Backports of the fix are available for some earlier releases: 3.44.6 and 3.50.7."
    const [major, minor, patch] = sqlite.split(".").map(Number);
    return (
        major === 3 &&
        minor >= 7 &&
        (minor < 51 || (minor === 51 && patch < 3)) &&
        !(minor === 44 && patch >= 6) &&
        !(minor === 50 && patch >= 7)
    );
}

function latestHostSqliteVersion(host: HostSqliteLogSource): string | undefined {
    let binaryMtime: number;
    try {
        const stat = statSync(host.binaryPath);
        if (!stat.isFile()) return undefined;
        binaryMtime = stat.mtimeMs;
    } catch {
        return undefined;
    }
    // MAGIC_CONTEXT_LOG_PATH can point every host at one log file, so a file's
    // name does not say which host wrote a line. The harness recorded in the
    // line does.
    for (const line of readLogLines(host.files).reverse()) {
        if (!line.includes("host SQLite runtime ")) continue;
        const parsed = parseLogLine(line);
        if (parsed?.message !== "host SQLite runtime" || parsed.kv.harness !== host.harness)
            continue;
        const { runtime, binding, version, sqlite } = parsed.kv;
        if (
            Date.parse(parsed.ts) < binaryMtime ||
            !/^\d+\.\d+\.\d+$/.test(sqlite ?? "") ||
            !/^\d+\.\d+\.\d+(?:[-+][\w.-]+)?$/.test(version ?? "") ||
            !(
                (runtime === "Bun" && binding === "bun:sqlite") ||
                ((runtime === "Node.js" || runtime === "Electron") && binding === "node:sqlite")
            )
        )
            return undefined;
        return sqlite;
    }
    return undefined;
}
