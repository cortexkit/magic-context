import { type ChildProcess, spawn } from "node:child_process";
import { inRootAsyncContext } from "../shared/sqlite";
import { PACKAGE_NAME } from "./plugin-package";

const TIME_LIMIT_MS = 60_000;
/** Lets npm undo a half-finished install before the command is killed. */
const GRACE_MS = 5_000;
const POLL_MS = 50;

/**
 * How the command ended. After `not-started` it has changed nothing. After every
 * other end it is no longer running, so its files can be looked at.
 */
export type HostCommandEnd =
    | { kind: "not-started"; reason: string }
    | { kind: "succeeded" }
    | { kind: "failed"; reason: string };

export interface HostCommandOptions {
    signal: AbortSignal;
    timeoutMs?: number;
}

/** Send a signal to the command and everything it started. False when nothing is left. */
function signalGroup(child: ChildProcess, signal: NodeJS.Signals | 0): boolean {
    if (child.pid === undefined) return false;
    try {
        // The command leads its own process group; a negative number names the group.
        return process.kill(-child.pid, signal);
    } catch {
        return false;
    }
}

/** End the whole command. `done` runs once nothing of it is left. */
function endCommand(child: ChildProcess, hasExited: () => boolean, done: () => void): void {
    if (process.platform === "win32") {
        // Windows has no process groups; taskkill /T ends the child processes too.
        const killer = spawn("taskkill", ["/PID", String(child.pid), "/T", "/F"], {
            stdio: "ignore",
            windowsHide: true,
        });
        let finished = false;
        const finish = () => {
            if (finished) return;
            finished = true;
            if (!hasExited()) child.kill();
            waitUntilEnded(hasExited, done);
        };
        killer.on("error", finish);
        killer.on("exit", finish);
        return;
    }
    signalGroup(child, "SIGTERM");
    const killAt = Date.now() + GRACE_MS;
    let killed = false;
    waitUntilEnded(() => {
        // A killed process can stay listed until its parent collects it, but it
        // does nothing any more. So after SIGKILL the command's own exit is enough.
        if (hasExited() && (killed || !signalGroup(child, 0))) return true;
        if (!killed && Date.now() >= killAt) {
            killed = true;
            signalGroup(child, "SIGKILL");
        }
        return false;
    }, done);
}

function waitUntilEnded(isEnded: () => boolean, done: () => void): void {
    if (isEnded()) {
        done();
        return;
    }
    const timer = setInterval(() => {
        if (!isEnded()) return;
        clearInterval(timer);
        done();
    }, POLL_MS);
    timer.unref?.();
}

/**
 * Let OpenCode itself install a version and write it into the global settings:
 * `opencode plugin <package>@<version> --global --force`.
 *
 * After the time limit or a cancel, the command and all processes it started
 * are ended first, and only then does the promise resolve. Left running, it
 * could still change the settings after they were looked at.
 */
export function runHostCommand(
    version: string,
    options: HostCommandOptions,
): Promise<HostCommandEnd> {
    const { signal, timeoutMs = TIME_LIMIT_MS } = options;
    if (signal.aborted) return Promise.resolve({ kind: "failed", reason: "cancelled" });
    return inRootAsyncContext(
        () =>
            new Promise<HostCommandEnd>((resolve) => {
                let exited = false;
                let stopReason: string | null = null;
                let timer: ReturnType<typeof setTimeout> | undefined;
                const settle = (end: HostCommandEnd) => {
                    clearTimeout(timer);
                    signal.removeEventListener("abort", cancel);
                    resolve(end);
                };
                const stop = (reason: string) => {
                    if (stopReason !== null || exited) return;
                    stopReason = reason;
                    endCommand(
                        child,
                        () => exited,
                        () => settle({ kind: "failed", reason }),
                    );
                };
                const cancel = () => stop("cancelled");

                let child: ChildProcess;
                try {
                    child = spawn(
                        "opencode",
                        ["plugin", `${PACKAGE_NAME}@${version}`, "--global", "--force"],
                        {
                            stdio: "ignore",
                            windowsHide: true,
                            // Its own process group, so that all of it can be ended.
                            detached: process.platform !== "win32",
                        },
                    );
                } catch (error) {
                    settle({ kind: "not-started", reason: String(error) });
                    return;
                }
                child.on("error", (error) => {
                    // Without a process id the program was never started.
                    if (child.pid !== undefined) return;
                    exited = true;
                    settle({ kind: "not-started", reason: String(error) });
                });
                child.on("exit", (code, endedBy) => {
                    exited = true;
                    if (stopReason !== null) return;
                    if (code === 0) settle({ kind: "succeeded" });
                    else settle({ kind: "failed", reason: `ended with ${endedBy ?? code}` });
                });
                timer = setTimeout(
                    () => stop(`did not end within ${timeoutMs / 1000} seconds`),
                    timeoutMs,
                );
                timer.unref?.();
                signal.addEventListener("abort", cancel, { once: true });
            }),
    );
}
