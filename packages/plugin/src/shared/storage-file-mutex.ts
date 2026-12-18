import { execFileSync } from "node:child_process";
import { createHash, randomUUID } from "node:crypto";
import { readdirSync, readFileSync, rmdirSync, rmSync } from "node:fs";
import { join } from "node:path";
import { log } from "./logger";
import { isPidAlive, readProcessStartTime } from "./rpc-utils";
import {
    ensurePrivateStorageDirectorySync,
    writeStorageFileAtomicSync,
    writeStorageFileSync,
} from "./storage-permissions";

interface Ticket {
    choosing: boolean;
    number: number;
    birth: string | null;
    checksum: string;
}
const ticketChecksum = (name: string, ticket: Ticket) =>
    createHash("sha256")
        .update(JSON.stringify([name, ticket.choosing, ticket.number, ticket.birth]))
        .digest("hex");
function processBirth(pid: number): string | null {
    if (process.platform === "linux") {
        try {
            const stat = readFileSync(`/proc/${pid}/stat`, "utf8");
            const ticks = stat
                .slice(stat.lastIndexOf(")") + 2)
                .trim()
                .split(/\s+/)[19];
            if (!ticks || !/^\d+$/.test(ticks)) return null;
            return `${readFileSync("/proc/sys/kernel/random/boot_id", "utf8").trim()}:${ticks}`;
        } catch {
            return null;
        }
    }
    if (process.platform === "darwin") {
        try {
            return (
                execFileSync("ps", ["-p", String(pid), "-o", "lstart="], {
                    encoding: "utf8",
                    timeout: 1000,
                    windowsHide: true,
                    env: { ...process.env, TZ: "UTC", LC_ALL: "C" },
                    stdio: ["ignore", "pipe", "pipe"],
                }).trim() || null
            );
        } catch {
            return null;
        }
    }
    const start = readProcessStartTime(pid);
    return start === null ? null : String(start);
}
const pause = new Int32Array(new SharedArrayBuffer(4));

/**
 * Lamport's bakery mutex using unique contender files on a local filesystem.
 * Exclusive creation and atomic replacement work on POSIX and Windows. A dead
 * owner is removed by PID/start-time evidence, never by age: a paused live
 * publisher must not lose its lock. Uncertain liveness refuses after the budget.
 * Unique names mean reclaiming a dead ticket cannot unlink a successor's lock.
 */
export function withStorageFileMutex<T>(directory: string, work: () => T, timeoutMs = 1000): T {
    const deadline = performance.now() + timeoutMs;
    const name = `${process.pid}-${randomUUID()}.lock`;
    const ownPath = join(directory, name);
    const birth = processBirth(process.pid);
    const ticket: Ticket = { choosing: true, number: 0, birth, checksum: "" };
    const encodedTicket = () =>
        JSON.stringify({ ...ticket, checksum: ticketChecksum(name, ticket) });
    for (;;) {
        try {
            ensurePrivateStorageDirectorySync(directory);
            writeStorageFileSync(ownPath, encodedTicket(), { flag: "wx", forcePrivate: true });
            break;
        } catch (error) {
            // The write can fail after it created the file. Only this call uses this name,
            // so remove that empty ticket: its live owner would otherwise block every
            // contender for this directory until the process exits. If the removal fails,
            // the caller still sees the write error.
            try {
                rmSync(ownPath, { force: true });
            } catch (cleanupError) {
                log(
                    `[magic-context] storage mutex could not remove its unwritten ticket ${ownPath}: ${String(cleanupError)}`,
                );
            }
            // A peer can remove the empty directory before this process writes its ticket.
            // On macOS, this race can also give EEXIST from mkdir or EINVAL from open.
            const code = (error as NodeJS.ErrnoException).code;
            if (
                (code !== "ENOENT" && code !== "EEXIST" && code !== "EINVAL") ||
                performance.now() >= deadline
            )
                throw error;
        }
    }
    const peers = (): [string, Ticket | null][] => {
        const found: [string, Ticket | null][] = [];
        for (const other of readdirSync(directory)) {
            const match = /^((\d+)-[\da-f-]+\.lock)(?:\.\2\.[\da-f]{12}\.tmp)?$/.exec(other);
            if (!match) continue;
            const [, ticketName, owner] = match;
            if (!ticketName || ticketName === name) continue;
            const temporary = other !== ticketName;
            const pid = Number(owner);
            const otherPath = join(directory, other);
            let value: Ticket | null = null;
            try {
                const parsed = JSON.parse(readFileSync(otherPath, "utf8")) as Ticket;
                if (
                    typeof parsed.choosing === "boolean" &&
                    Number.isSafeInteger(parsed.number) &&
                    parsed.number >= 0 &&
                    (parsed.birth === null || typeof parsed.birth === "string") &&
                    parsed.checksum === ticketChecksum(ticketName, parsed)
                )
                    value = parsed;
            } catch (error) {
                if ((error as NodeJS.ErrnoException).code === "ENOENT") continue;
            }
            const alive = isPidAlive(pid);
            const actualBirth = alive === "alive" && value?.birth ? processBirth(pid) : null;
            if (
                alive === "dead" ||
                (actualBirth !== null && value?.birth && actualBirth !== value.birth)
            ) {
                try {
                    rmSync(otherPath, { force: true });
                } catch (error) {
                    if (!temporary) throw error;
                    log(
                        `[magic-context] storage mutex could not remove a dead writer's temporary ticket ${otherPath}: ${String(error)}`,
                    );
                }
                continue;
            }
            // Until it is renamed to the lock filename, a temp file is not a contender.
            if (!temporary) found.push([other, value]);
        }
        return found;
    };
    try {
        ticket.number = 1 + Math.max(0, ...peers().map(([, value]) => value?.number ?? 0));
        ticket.choosing = false;
        writeStorageFileAtomicSync(ownPath, encodedTicket(), true);
        while (
            peers().some(
                ([other, value]) =>
                    !value ||
                    value.choosing ||
                    value.number < ticket.number ||
                    (value.number === ticket.number && other < name),
            )
        ) {
            if (performance.now() >= deadline)
                throw new Error("Storage safety publication lock is unavailable");
            Atomics.wait(pause, 0, 0, 10);
        }
        const result = work();
        if (result && typeof (result as { then?: unknown }).then === "function")
            throw new TypeError("Storage publication mutex requires synchronous work");
        return result;
    } finally {
        rmSync(ownPath, { force: true });
        try {
            rmdirSync(directory);
        } catch {
            // Do not remove a live contender's ticket.
        }
    }
}
