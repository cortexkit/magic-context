import { readFileSync } from "node:fs";
import { Database } from "./sqlite";

/** Linux counts a process's read calls; other systems have no counter a test can use. */
export const canCountFileReads = process.platform === "linux";

function readCalls(): number {
    const line = /^syscr: (\d+)$/m.exec(readFileSync("/proc/self/io", "utf8"));
    if (!line) throw new Error("/proc/self/io has no syscr line");
    return Number(line[1]);
}

/**
 * How many pages `read` fetches from the SQLite file at `path`. A new connection
 * starts with an empty page cache and SQLite fetches each page with one read
 * call, so the count follows the pages a query visits, not the machine's speed.
 */
export function countPageReads<T>(
    path: string,
    read: (db: Database) => T,
): { value: T; reads: number } {
    const db = new Database(path);
    try {
        // Load the schema first; its size is not part of the measurement.
        db.prepare("SELECT COUNT(*) FROM sqlite_master").get();
        const before = readCalls();
        const value = read(db);
        return { value, reads: readCalls() - before };
    } finally {
        db.close();
    }
}
