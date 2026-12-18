import { afterEach, beforeEach, expect, spyOn, test } from "bun:test";
import { createHash } from "node:crypto";
import * as fs from "node:fs";
import { existsSync, readdirSync, readFileSync, rmdirSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import * as logger from "./logger";
import { __resetRpcIdentityTestHooks, __setRpcIdentityTestHooks } from "./rpc-utils";
import { withStorageFileMutex } from "./storage-file-mutex";
import * as permissions from "./storage-permissions";
import { listOpenFiles } from "./test-open-files";
import { createTestTempDir } from "./test-temp-dir";

const mutex = join(import.meta.dir, "storage-file-mutex.ts");
let now = 0;
let restoreClock: () => void;
beforeEach(() => {
    now = 0;
    const clock = spyOn(performance, "now").mockImplementation(() => now);
    restoreClock = () => clock.mockRestore();
});
afterEach(() => restoreClock());

test("mutex removes its empty directory after sequential operations and thrown work", () => {
    const { dir: root, cleanup } = createTestTempDir("mc-mutex-sequence-");
    const directory = join(root, "locks");
    try {
        for (let i = 0; i < 2; i++) {
            expect(withStorageFileMutex(directory, () => i)).toBe(i);
            expect(existsSync(directory)).toBe(false);
        }
        expect(() =>
            withStorageFileMutex(directory, () => {
                throw new Error("work failed");
            }),
        ).toThrow("work failed");
        expect(existsSync(directory)).toBe(false);
    } finally {
        cleanup();
    }
});

test("mutex directory cleanup preserves a ticket published during locked work", () => {
    const { dir: root, cleanup } = createTestTempDir("mc-mutex-ticket-");
    const directory = join(root, "locks");
    const contender = join(directory, `${process.pid}-00000000-0000-0000-0000-000000000000.lock`);
    try {
        expect(
            withStorageFileMutex(directory, () => {
                writeFileSync(contender, "choosing", { mode: 0o600 });
                return "done";
            }),
        ).toBe("done");
        expect(readFileSync(contender, "utf8")).toBe("choosing");
        expect(readdirSync(directory)).toHaveLength(1);
        rmSync(contender);
        withStorageFileMutex(directory, () => undefined);
        expect(existsSync(directory)).toBe(false);
    } finally {
        cleanup();
    }
});

test("mutex retries ticket creation when empty-directory cleanup wins the mkdir race", () => {
    const { dir: root, cleanup } = createTestTempDir("mc-mutex-rmdir-");
    const directory = join(root, "locks");
    const write = permissions.writeStorageFileSync;
    let attempts = 0;
    const writer = spyOn(permissions, "writeStorageFileSync").mockImplementation((...args) => {
        if (attempts++ === 0) rmdirSync(directory);
        return write(...args);
    });
    try {
        expect(withStorageFileMutex(directory, () => "acquired")).toBe("acquired");
        // The successful contender also rewrites its ticket atomically once.
        expect(attempts).toBe(3);
    } finally {
        writer.mockRestore();
        cleanup();
    }
});

test("mutex retries mkdir after EEXIST during lock directory cleanup", () => {
    const { dir: root, cleanup } = createTestTempDir("mc-mutex-mkdir-race-");
    const directory = join(root, "locks");
    const mkdir = fs.mkdirSync;
    let attempts = 0;
    const mkdirSpy = spyOn(fs, "mkdirSync").mockImplementation((...args) => {
        if (args[0] === directory && attempts++ === 0) {
            throw Object.assign(new Error("lock mkdir raced with cleanup"), { code: "EEXIST" });
        }
        return mkdir(...args);
    });
    try {
        expect(withStorageFileMutex(directory, () => "acquired")).toBe("acquired");
        expect(attempts).toBeGreaterThan(1);
    } finally {
        mkdirSpy.mockRestore();
        cleanup();
    }
});

test("mutex retries ticket creation after EINVAL during lock directory cleanup", () => {
    const { dir: root, cleanup } = createTestTempDir("mc-mutex-open-race-");
    const directory = join(root, "locks");
    const write = permissions.writeStorageFileSync;
    let attempts = 0;
    const writer = spyOn(permissions, "writeStorageFileSync").mockImplementation((...args) => {
        if (attempts++ === 0) {
            rmdirSync(directory);
            throw Object.assign(new Error("ticket open raced with cleanup"), { code: "EINVAL" });
        }
        return write(...args);
    });
    try {
        expect(withStorageFileMutex(directory, () => "acquired")).toBe("acquired");
        expect(attempts).toBe(3);
    } finally {
        writer.mockRestore();
        cleanup();
    }
});

test("mutex keeps retrying ticket creation while cleanups remove the directory", () => {
    const { dir: root, cleanup } = createTestTempDir("mc-mutex-rmdir-repeat-");
    const directory = join(root, "locks");
    const write = permissions.writeStorageFileSync;
    let attempts = 0;
    const writer = spyOn(permissions, "writeStorageFileSync").mockImplementation((...args) => {
        // Three releases in sequence each remove the empty directory.
        if (attempts++ < 3) rmdirSync(directory);
        return write(...args);
    });
    try {
        expect(withStorageFileMutex(directory, () => "acquired")).toBe("acquired");
        expect(attempts).toBe(5);
    } finally {
        writer.mockRestore();
        cleanup();
    }
});

test("mutex retries when retirement removes the lock directory before validation", () => {
    const { dir: root, cleanup } = createTestTempDir("mc-mutex-validate-race-");
    const directory = join(root, "locks");
    const lstatSync = fs.lstatSync;
    let removals = 0;
    const lstat = spyOn(fs, "lstatSync").mockImplementation((...args) => {
        if (args[0] === directory && removals < 2) {
            rmdirSync(directory);
            removals++;
        }
        return lstatSync(...args);
    });
    try {
        expect(withStorageFileMutex(directory, () => "acquired")).toBe("acquired");
        expect(removals).toBe(2);
        expect(existsSync(directory)).toBe(false);
    } finally {
        lstat.mockRestore();
        cleanup();
    }
});

async function holder(root: string) {
    const script = `
 import { readSync } from 'node:fs';
import { withStorageFileMutex } from ${JSON.stringify(mutex)};
withStorageFileMutex(${JSON.stringify(join(root, "locks"))}, () => {
 console.log('HELD');
  readSync(0, Buffer.alloc(1), 0, 1, null);
});`;
    const child = Bun.spawn([process.execPath, "--eval", script], {
        env: {
            ...process.env,
            XDG_DATA_HOME: root,
            XDG_CONFIG_HOME: root,
            MAGIC_CONTEXT_STORAGE_DIR: root,
            MAGIC_CONTEXT_TEST_DATA_DIR: root,
        },
        stdout: "pipe",
        stderr: "pipe",
        stdin: "pipe",
        windowsHide: true,
    });
    const reader = child.stdout.getReader();
    try {
        const decoder = new TextDecoder();
        let ready = "";
        while (!ready.includes("HELD\n")) {
            const chunk = await reader.read();
            if (chunk.done) throw new Error("mutex holder exited before acquiring its ticket");
            ready += decoder.decode(chunk.value, { stream: true });
        }
    } finally {
        reader.releaseLock();
    }
    if (process.platform === "darwin") {
        const files = listOpenFiles(child.pid);
        // A paused child's isolation cannot be established from a missing inventory.
        if (!files.available) throw new Error(files.reason);
        const names = files.paths;
        expect(
            names.some((line) =>
                /\/(?:\.local\/share\/opencode|\.local\/share\/cortexkit\/magic-context|\.config\/(?:opencode|cortexkit))\//.test(
                    line,
                ),
            ),
        ).toBe(false);
        console.log(`REVIEW_LSOF pid=${child.pid} paths=${names.length} forbidden=0`);
    }
    return child;
}

function expectMutexRefusalAtDeadline(directory: string, budgetMs = 200) {
    const deadline = now + budgetMs;
    const waitedAt: number[] = [];
    const wait = spyOn(Atomics, "wait").mockImplementation(() => {
        waitedAt.push(now);
        // The native retry sleep is synchronous. Move to one tick before
        // expiry on the first suspension and to expiry on the second.
        now = waitedAt.length === 1 ? deadline - 1 : now + 1;
        return "timed-out";
    });
    let entered = false;
    try {
        expect(() =>
            withStorageFileMutex(
                directory,
                () => {
                    entered = true;
                },
                budgetMs,
            ),
        ).toThrow("Storage safety publication lock is unavailable");
        expect(entered).toBe(false);
        expect(waitedAt).toEqual([deadline - budgetMs, deadline - 1]);
        expect(readdirSync(directory)).toHaveLength(1);
    } finally {
        wait.mockRestore();
    }
}

function choosingTicket(directory: string, pid: number) {
    const name = `${pid}-00000000-0000-0000-0000-000000000000.lock`;
    const path = join(directory, name);
    const ticket = { choosing: true, number: 0, birth: null };
    const checksum = createHash("sha256")
        .update(JSON.stringify([name, ticket.choosing, ticket.number, ticket.birth]))
        .digest("hex");
    const encoded = JSON.stringify({ ...ticket, checksum });
    writeFileSync(path, encoded, { mode: 0o600 });
    return { path, encoded };
}

test.skipIf(process.platform === "win32")(
    "mutex removes an exited writer's temporary ticket without removing live files",
    () => {
        const { dir: root, cleanup } = createTestTempDir("mc-mutex-dead-temp-");
        const directory = join(root, "locks");
        fs.mkdirSync(directory, { mode: 0o700 });
        const deadPid = process.pid + 1;
        const ticket = choosingTicket(directory, deadPid);
        const deadTemp = `${ticket.path}.${deadPid}.001122aabbcc.tmp`;
        const liveTemp = join(
            directory,
            `${process.pid}-00000000-0000-0000-0000-000000000000.lock.${process.pid}.001122aabbcc.tmp`,
        );
        writeFileSync(deadTemp, ticket.encoded, { mode: 0o600 });
        writeFileSync(liveTemp, "unpublished", { mode: 0o600 });
        __setRpcIdentityTestHooks({
            processKill: (pid) => {
                if (pid === deadPid)
                    throw Object.assign(new Error("No such process"), { code: "ESRCH" });
            },
        });
        try {
            expect(withStorageFileMutex(directory, () => "acquired")).toBe("acquired");
            expect(existsSync(ticket.path)).toBe(false);
            expect(existsSync(deadTemp)).toBe(false);
            expect(readFileSync(liveTemp, "utf8")).toBe("unpublished");
            rmSync(liveTemp);
            withStorageFileMutex(directory, () => undefined);
            expect(existsSync(directory)).toBe(false);
        } finally {
            __resetRpcIdentityTestHooks();
            cleanup();
        }
    },
);

test.skipIf(process.platform === "win32")(
    "independent mutex: paused live holder is not taken over, dead holder is reclaimed",
    async () => {
        const { dir: root, cleanup } = createTestTempDir("mc-mutex-review-");
        const child = await holder(root);
        try {
            process.kill(child.pid, "SIGSTOP");
            expectMutexRefusalAtDeadline(join(root, "locks"));
            process.kill(child.pid, "SIGKILL");
            await child.exited;
            let reached = false;
            withStorageFileMutex(
                join(root, "locks"),
                () => {
                    reached = true;
                },
                200,
            );
            expect(reached).toBe(true);
            expect(existsSync(join(root, "locks"))).toBe(false);
        } finally {
            if (child.exitCode === null) {
                child.kill("SIGKILL");
                await child.exited;
            }
            cleanup();
        }
    },
    15000,
);

test.skipIf(process.platform === "win32")(
    "independent mutex: corrupt live-owner identity refuses within a bound",
    async () => {
        const { dir: root, cleanup } = createTestTempDir("mc-mutex-review-");
        const child = await holder(root);
        try {
            const locks = join(root, "locks");
            const ticket = join(locks, readdirSync(locks)[0]!);
            expect(JSON.parse(readFileSync(ticket, "utf8")).birth).toBeString();
            writeFileSync(ticket, "inconclusive owner identity", { mode: 0o600 });
            expectMutexRefusalAtDeadline(locks);
            child.stdin.end();
            expect(await child.exited).toBe(0);
            expect(withStorageFileMutex(locks, () => "acquired")).toBe("acquired");
        } finally {
            if (child.exitCode === null) child.kill("SIGKILL");
            await child.exited;
            cleanup();
        }
    },
    15000,
);

test.skipIf(process.platform === "win32")(
    "independent mutex: denied PID probe is inconclusive and refuses within a bound",
    async () => {
        const { dir: root, cleanup } = createTestTempDir("mc-mutex-inconclusive-review-");
        const child = await holder(root);
        try {
            __setRpcIdentityTestHooks({
                processKill: () => {
                    throw Object.assign(new Error("Denied PID probe"), { code: "EPERM" });
                },
            });
            const locks = join(root, "locks");
            expectMutexRefusalAtDeadline(locks);
            child.stdin.end();
            expect(await child.exited).toBe(0);
            expect(withStorageFileMutex(locks, () => "acquired")).toBe("acquired");
        } finally {
            __resetRpcIdentityTestHooks();
            if (child.exitCode === null) child.kill("SIGKILL");
            await child.exited;
            cleanup();
        }
    },
    15000,
);

/** Create the ticket file the way a real open would, then fail before any byte is written. */
function failTicketWriteAfterCreate() {
    return spyOn(permissions, "writeStorageFileSync").mockImplementationOnce((path) => {
        fs.closeSync(fs.openSync(path as string, "wx", 0o600));
        throw Object.assign(new Error("injected ticket write failure"), { code: "ENOSPC" });
    });
}

async function acquireInChild(directory: string, root: string) {
    const script = `
import { withStorageFileMutex } from ${JSON.stringify(mutex)};
withStorageFileMutex(${JSON.stringify(directory)}, () => console.log('ACQUIRED'), 200);`;
    const child = Bun.spawn([process.execPath, "--eval", script], {
        env: {
            ...process.env,
            XDG_DATA_HOME: root,
            XDG_CONFIG_HOME: root,
            MAGIC_CONTEXT_STORAGE_DIR: root,
            MAGIC_CONTEXT_TEST_DATA_DIR: root,
        },
        stdout: "pipe",
        stderr: "pipe",
        windowsHide: true,
    });
    const [exit, stdout, stderr] = await Promise.all([
        child.exited,
        new Response(child.stdout).text(),
        new Response(child.stderr).text(),
    ]);
    return { exit, stdout, stderr };
}

test("a ticket whose write fails after creation is removed, so later acquisitions proceed", async () => {
    const { dir: root, cleanup } = createTestTempDir("mc-mutex-failed-write-");
    const directory = join(root, "locks");
    const writer = failTicketWriteAfterCreate();
    try {
        // The caller sees the write failure itself, not a cleanup or lock error.
        expect(() => withStorageFileMutex(directory, () => "unreached")).toThrow(
            "injected ticket write failure",
        );
        expect(existsSync(directory) ? readdirSync(directory) : []).toEqual([]);
        // This process stays alive, so a ticket left behind would make both of these
        // refuse when their short budgets run out.
        expect(withStorageFileMutex(directory, () => "same process", 200)).toBe("same process");
        const second = await acquireInChild(directory, root);
        expect(second.stdout, second.stderr).toContain("ACQUIRED");
        expect(second.exit).toBe(0);
    } finally {
        writer.mockRestore();
        cleanup();
    }
}, 15000);

test("a failed ticket write leaves another contender's ticket in place", () => {
    const { dir: root, cleanup } = createTestTempDir("mc-mutex-failed-write-peer-");
    const directory = join(root, "locks");
    // A live contender (this process) that is still choosing its number.
    const peer = join(directory, `${process.pid}-00000000-0000-0000-0000-000000000000.lock`);
    fs.mkdirSync(directory, { mode: 0o700 });
    writeFileSync(peer, "choosing", { mode: 0o600 });
    const writer = failTicketWriteAfterCreate();
    try {
        expect(() => withStorageFileMutex(directory, () => "unreached")).toThrow(
            "injected ticket write failure",
        );
        expect(readdirSync(directory)).toEqual([peer.slice(directory.length + 1)]);
        expect(readFileSync(peer, "utf8")).toBe("choosing");
    } finally {
        writer.mockRestore();
        cleanup();
    }
});

test("when the unwritten ticket cannot be removed, the write error wins and the path is logged", () => {
    const { dir: root, cleanup } = createTestTempDir("mc-mutex-failed-write-cleanup-");
    const directory = join(root, "locks");
    const writer = failTicketWriteAfterCreate();
    const rm = fs.rmSync;
    let refusedPath: string | undefined;
    const remover = spyOn(fs, "rmSync").mockImplementation((...args) => {
        if (refusedPath === undefined && String(args[0]).endsWith(".lock")) {
            refusedPath = String(args[0]);
            throw Object.assign(new Error("injected removal failure"), { code: "EACCES" });
        }
        return rm(...args);
    });
    const logged = spyOn(logger, "log");
    try {
        expect(() => withStorageFileMutex(directory, () => "unreached")).toThrow(
            "injected ticket write failure",
        );
        expect(refusedPath).toBeString();
        const lines = logged.mock.calls.map((call) => String(call[0]));
        expect(lines.filter((line) => line.includes(refusedPath!))).toHaveLength(1);
        remover.mockRestore();
        // The empty ticket still has a live owner, so a later acquisition waits for
        // it and refuses within its budget.
        expectMutexRefusalAtDeadline(directory, 100);
    } finally {
        logged.mockRestore();
        remover.mockRestore();
        writer.mockRestore();
        cleanup();
    }
});
