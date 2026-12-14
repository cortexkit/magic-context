/**
 * Holds a SQLite write lock from a separate process, for lock-contention tests.
 *
 * Run directly as `bun sqlite-write-locker-test-support.ts <db> <holdMs>`, the file
 * opens the database, takes the write lock with BEGIN IMMEDIATE, prints `LOCKED`,
 * holds the lock for `holdMs`, commits and prints `RELEASED`. With `--gated`,
 * the hold interval starts only after the parent closes the child's stdin.
 *
 * The lock has to come from a different process. A second connection in the
 * test's own process cannot release its lock while the test's main thread is
 * blocked inside SQLite's busy wait, so the wait would always time out and a test
 * could never observe a writer that waits and then succeeds.
 */
import { Database } from "bun:sqlite";

export interface SqliteWriteLocker {
    /** Resolves with the locker's exit code after it has committed and exited. */
    exited: Promise<number>;
}

type Lock = "write" | "exclusive" | { read: string };

async function startLocker(
    dbPath: string,
    holdMs: number,
    gated: boolean,
    lock: Lock = "write",
): Promise<SqliteWriteLocker & { release: () => void }> {
    const args = ["bun", import.meta.path, dbPath, String(holdMs)];
    if (gated) args.push("--gated", JSON.stringify(lock));
    const child = Bun.spawn(args, {
        stdin: "pipe",
        stdout: "pipe",
        stderr: "pipe",
        windowsHide: true,
    });
    const reader = child.stdout.getReader();
    const decoder = new TextDecoder();
    let seen = "";
    while (!seen.includes("LOCKED\n")) {
        const chunk = await reader.read();
        if (chunk.done) {
            const stderr = await new Response(child.stderr).text();
            throw new Error(`sqlite write locker exited before locking: ${stderr}`);
        }
        seen += decoder.decode(chunk.value, { stream: true });
    }
    // Keep consuming the child's pipe after LOCKED. A short-lived locker can
    // finish before Bun delivers its exit notification if stdout is left unread.
    const exited = (async () => {
        try {
            for (let chunk = await reader.read(); !chunk.done; chunk = await reader.read()) {
                seen += decoder.decode(chunk.value, { stream: true });
            }
        } finally {
            reader.releaseLock();
        }
        const code = await child.exited;
        if (code === 0 && !seen.includes("RELEASED\n"))
            throw new Error("sqlite write locker exited without releasing its lock");
        return code;
    })();
    let released = false;
    return {
        exited,
        release: () => {
            if (released) return;
            released = true;
            child.stdin.end();
        },
    };
}

/** Start the locker and resolve once it reports that it holds the write lock. */
export function startSqliteWriteLocker(dbPath: string, holdMs: number): Promise<SqliteWriteLocker> {
    return startLocker(dbPath, holdMs, false);
}

/** Keep the lock until release(); an exit code of zero confirms the commit. */
export function startGatedSqliteWriteLocker(dbPath: string, holdMs = 0) {
    return startLocker(dbPath, holdMs, true);
}

/** Use an exclusive lock to block reads, or a read transaction to block COMMIT in DELETE mode. */
export function startGatedSqliteLocker(dbPath: string, lock: Lock) {
    return startLocker(dbPath, 0, true, lock);
}

async function main(): Promise<void> {
    const [dbPath, holdArg, gate, lockArg] = process.argv.slice(2);
    const holdMs = Number(holdArg);
    if (!dbPath || !Number.isFinite(holdMs) || holdMs < 0) {
        process.stderr.write("usage: sqlite-write-locker-test-support.ts <db> <holdMs>\n");
        process.exit(2);
    }
    const db = new Database(dbPath);
    db.exec("PRAGMA busy_timeout = 5000");
    const lock: Lock = lockArg ? JSON.parse(lockArg) : "write";
    if (typeof lock === "object") db.exec(`BEGIN; ${lock.read}`);
    else db.exec(lock === "exclusive" ? "BEGIN EXCLUSIVE" : "BEGIN IMMEDIATE");
    process.stdout.write("LOCKED\n");
    if (gate === "--gated") await new Response(Bun.stdin.stream()).arrayBuffer();
    if (holdMs > 0) Bun.sleepSync(holdMs);
    db.exec("COMMIT");
    db.close();
    process.stdout.write("RELEASED\n");
}

if (import.meta.main) await main();
