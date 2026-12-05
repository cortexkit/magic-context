import { expect, it, jest, spyOn } from "bun:test";
import { ChildProcess } from "node:child_process";
import { readFileSync, rmSync, writeFileSync } from "node:fs";
import { createServer, type Socket } from "node:net";
import { constants, tmpdir } from "node:os";
import path from "node:path";
import { createTestTempDirFromPath } from "../../../shared/test-temp-dir";
import { type MapMemoryInput, seedIdentifierCandidates } from "./map-memories-prompt";

const realSetTimeout = setTimeout;
const realClearTimeout = clearTimeout;

const memories: MapMemoryInput[] = [
    { id: 1, category: "ARCHITECTURE", content: "Named path", candidates: ["src/known.ts"] },
    { id: 2, category: "ARCHITECTURE", content: "FactAlpha handles the request.", candidates: [] },
];

async function withGitStub(source: string, run: (directory: string) => Promise<void>) {
    const directory = createTestTempDirFromPath(path.join(tmpdir(), "mc-map-async-git-"));
    const previousPath = process.env.PATH;
    writeFileSync(path.join(directory, "git"), `#!${process.execPath}\n${source}`, { mode: 0o755 });
    process.env.PATH = `${directory}${path.delimiter}${previousPath ?? ""}`;
    try {
        await run(directory);
    } finally {
        if (previousPath === undefined) delete process.env.PATH;
        else process.env.PATH = previousPath;
        // A failed assertion must not leave the fixture's deliberately hung child alive.
        try {
            const pid = Number(readFileSync(path.join(directory, "git.pid"), "utf8"));
            if (Number.isInteger(pid) && pid > 0) process.kill(pid, "SIGKILL");
        } catch {
            // A completed lookup has already reaped its child.
        }
        rmSync(directory, { recursive: true, force: true });
    }
}

const recordPid = `import { writeFileSync } from "node:fs";
writeFileSync("git.pid", String(process.pid));`;

function expectGitReaped(directory: string) {
    const pid = Number(readFileSync(path.join(directory, "git.pid"), "utf8"));
    expect(Number.isInteger(pid) && pid > 0).toBe(true);
    let failure: unknown;
    try {
        process.kill(pid, 0);
    } catch (error) {
        failure = error;
    }
    expect(failure).toMatchObject({ code: "ESRCH" });
}

async function withGitPeer(
    onConnect: string,
    run: (directory: string, connected: Promise<Socket>) => Promise<void>,
) {
    const connected = Promise.withResolvers<Socket>();
    let peer: Socket | undefined;
    const server = createServer((socket) => {
        peer = socket;
        connected.resolve(socket);
    });
    await new Promise<void>((resolve, reject) => {
        server.once("error", reject);
        server.listen(0, "127.0.0.1", resolve);
    });
    let watchdog: ReturnType<typeof setTimeout> | undefined;
    try {
        const address = server.address();
        if (!address || typeof address === "string") throw new Error("missing Git fixture port");
        await withGitStub(
            `${recordPid}
import { createConnection } from "node:net";
const socket = createConnection(${address.port}, "127.0.0.1", () => { ${onConnect} });`,
            async (directory) => {
                const stuck = new Promise<never>((_, reject) => {
                    watchdog = realSetTimeout(
                        () => reject(new Error("Git fixture did not settle")),
                        15_000,
                    );
                });
                jest.useFakeTimers({ doNotFake: ["setImmediate"] });
                try {
                    await Promise.race([run(directory, connected.promise), stuck]);
                } finally {
                    jest.useRealTimers();
                }
            },
        );
    } finally {
        realClearTimeout(watchdog);
        peer?.destroy();
        server.close();
    }
}

function whileGitRuns(connected: Promise<Socket>, lookup: Promise<MapMemoryInput[]>) {
    return Promise.race([
        connected,
        lookup.then(() => {
            throw new Error("Git lookup settled before opening its handshake");
        }),
    ]);
}

it.skipIf(process.platform === "win32")(
    "identifier prepass keeps the event loop responsive during git lookup",
    async () => {
        await withGitPeer(
            `socket.once("data", () => {
                console.log("src/fact.ts:1:export const FactAlpha = 1;");
                socket.end();
            });`,
            async (directory, connected) => {
                const lookup = seedIdentifierCandidates(memories, directory);
                // Only the parent can release Git's result. It must handle the
                // connection while Git is live rather than blocking on its exit.
                const socket = await Promise.race([connected, lookup.then(() => null)]);
                expect(socket).not.toBeNull();
                socket?.write("release");
                const seeded = await lookup;
                expect(seeded[1]?.candidates).toEqual(["src/fact.ts"]);
                expectGitReaped(directory);
            },
        );
    },
    30_000,
);

it.skipIf(process.platform === "win32")(
    "identifier prepass kills timed-out git and preserves existing seeds",
    async () => {
        await withGitPeer(
            `process.on("SIGTERM", () => {});
            console.log("src/fact.ts:1:FactAlpha");
            socket.write("waiting");`,
            async (directory, connected) => {
                const lookup = seedIdentifierCandidates(memories, directory);
                const socket = await whileGitRuns(connected, lookup);
                await new Promise<void>((resolve) => socket.once("data", () => resolve()));
                // Git is now hanging with partial output and ignores SIGTERM.
                // Bun's execFile uses the fake clock for its own kill deadline.
                const kill = spyOn(ChildProcess.prototype, "kill");
                try {
                    jest.advanceTimersByTime(1_999);
                    expect(kill).not.toHaveBeenCalled();
                    jest.advanceTimersByTime(1);
                    expect(kill.mock.calls.map(([signal]) => signal)).toContain(
                        constants.signals.SIGKILL,
                    );
                } finally {
                    kill.mockRestore();
                }
                expect(await lookup).toBe(memories);
                expectGitReaped(directory);
            },
        );
    },
    30_000,
);

it.skipIf(process.platform === "win32")(
    "identifier prepass discards partial stdout when git fails",
    async () => {
        await withGitStub(
            `${recordPid}
console.log("src/fact.ts:1:FactAlpha");
process.exit(2);`,
            async (directory) => {
                expect(await seedIdentifierCandidates(memories, directory)).toBe(memories);
                expectGitReaped(directory);
            },
        );
    },
);

it.skipIf(process.platform === "win32")(
    "identifier prepass kills git when its output exceeds the byte cap",
    async () => {
        await withGitPeer(
            `console.log("src/fact.ts:1:FactAlpha");
            process.stdout.write("x".repeat(512 * 1024));`,
            async (directory) => {
                // Keep Git alive and the lookup clock frozen. Only the byte cap,
                // not natural exit or the timeout, can finish this lookup.
                expect(await seedIdentifierCandidates(memories, directory)).toBe(memories);
                expectGitReaped(directory);
            },
        );
    },
    30_000,
);
