import { AsyncLocalStorage } from "node:async_hooks";
import { createHash } from "node:crypto";
import {
    closeSync,
    constants,
    fstatSync,
    lstatSync,
    openSync,
    readdirSync,
    readSync,
    unlinkSync,
    utimesSync,
} from "node:fs";
import { join } from "node:path";
import { getMagicContextStorageDir } from "../../shared/data-path";
import { getHarness } from "../../shared/harness";
import { inRootAsyncContext } from "../../shared/sqlite";
import {
    ensurePrivateStorageDirectorySync,
    writeStorageFileAtomicSync,
} from "../../shared/storage-permissions";

const VERSION = 1;
const MAGIC = Buffer.from("MCTC", "ascii");
const HEADER_BYTES = 56; // magic, version, 32-byte tokenizer identity, 16-byte payload digest
const RECORD_BYTES = 20; // 128-bit string hash, uint32 exact count
const MAX_ENTRIES = 100_000;
const MAX_BYTES = HEADER_BYTES + MAX_ENTRIES * RECORD_BYTES;
const MAX_SESSIONS = 4;
const WRITE_UNITS = 256 * 1024;
const DAY_MS = 24 * 60 * 60 * 1000;
const FILE_NAME = /^[a-f0-9]{32}\.counts(?:\.[1-9]\d*\.[a-f0-9]{12}\.tmp)?$/;

interface SessionCounts {
    readonly directory: string;
    readonly path: string;
    table?: Map<string, number>;
    identity?: string;
    mtime?: number;
    timer?: NodeJS.Immediate;
    writePending?: boolean;
}

interface CountPass {
    state: SessionCounts;
    encodedUnits: number;
    open: boolean;
}

const countsByPath = new Map<string, SessionCounts>();
const passScope = new AsyncLocalStorage<CountPass>();

function hashString(text: string): string {
    // UTF-16LE preserves distinct JavaScript strings even with lone surrogates.
    return createHash("sha256").update(text, "utf16le").digest("hex").slice(0, 32);
}

function sidecarPath(directory: string, sessionId: string, harness: string): string {
    return join(directory, `${hashString(`${harness}\0${sessionId}`)}.counts`);
}

function ownsDirectory(directory: string): boolean {
    const stat = lstatSync(directory);
    return stat.isDirectory() && (process.platform === "win32" || (stat.mode & 0o077) === 0);
}

function payloadDigest(data: Buffer): Buffer {
    return createHash("sha256").update(data).digest().subarray(0, 16);
}

function readTable(state: SessionCounts, identity: string): Map<string, number> | undefined {
    let fd: number | undefined;
    try {
        if (!ownsDirectory(state.directory)) return;
        fd = openSync(state.path, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
        const stat = fstatSync(fd);
        const bytes = stat.size;
        if (
            !stat.isFile() ||
            (process.platform !== "win32" && (stat.mode & 0o077) !== 0) ||
            bytes < HEADER_BYTES ||
            bytes > MAX_BYTES ||
            (bytes - HEADER_BYTES) % RECORD_BYTES !== 0
        )
            return;
        const data = Buffer.allocUnsafe(bytes);
        let offset = 0;
        while (offset < bytes) {
            const read = readSync(fd, data, offset, bytes - offset, offset);
            if (!read) return;
            offset += read;
        }
        if (
            !data.subarray(0, 4).equals(MAGIC) ||
            data.readUInt32LE(4) !== VERSION ||
            data.toString("hex", 8, 40) !== identity ||
            !payloadDigest(data.subarray(HEADER_BYTES)).equals(data.subarray(40, HEADER_BYTES))
        )
            return;
        const table = new Map<string, number>();
        for (let at = HEADER_BYTES; at < bytes; at += RECORD_BYTES) {
            const key = data.toString("hex", at, at + 16);
            if (table.has(key)) return;
            table.set(key, data.readUInt32LE(at + 16));
        }
        state.mtime = stat.mtimeMs;
        return table;
    } catch {
        // A missing or unreadable cache is just a miss.
    } finally {
        if (fd !== undefined) {
            try {
                closeSync(fd);
            } catch {
                // The cache must not affect tokenization even on an I/O failure.
            }
        }
    }
}

function writeTable(state: SessionCounts): void {
    const { directory, path, table, identity } = state;
    if (!table || !identity || !table.size) return;
    try {
        ensurePrivateStorageDirectorySync(directory);
        const data = Buffer.allocUnsafe(HEADER_BYTES + table.size * RECORD_BYTES);
        MAGIC.copy(data);
        data.writeUInt32LE(VERSION, 4);
        data.write(identity, 8, "hex");
        let offset = HEADER_BYTES;
        for (const [hash, tokens] of table) {
            data.write(hash, offset, "hex");
            data.writeUInt32LE(tokens, offset + 16);
            offset += RECORD_BYTES;
        }
        payloadDigest(data.subarray(HEADER_BYTES)).copy(data, 40);
        writeStorageFileAtomicSync(path, data, true);
        state.mtime = Date.now();
    } catch {
        // A cache write must never change how a request is served.
    }
}

function removeFile(path: string): void {
    try {
        unlinkSync(path);
    } catch {
        // Cleanup is best effort; the age sweep can retry it.
    }
}

export function withTokenCountSidecar<T>(sessionId: string | null | undefined, run: () => T): T {
    if (!sessionId) return run();
    const directory = join(getMagicContextStorageDir(), "token-counts");
    const path = sidecarPath(directory, sessionId, getHarness());
    const state = countsByPath.get(path) ?? { directory, path };
    countsByPath.delete(path);
    countsByPath.set(path, state);
    if (countsByPath.size > MAX_SESSIONS) {
        const oldest = countsByPath.keys().next().value;
        if (oldest !== undefined) {
            const retired = countsByPath.get(oldest);
            if (retired) {
                if (retired.timer) clearImmediate(retired.timer);
                retired.table = undefined;
            }
            countsByPath.delete(oldest);
        }
    }
    return passScope.run({ state, open: true, encodedUnits: 0 }, run);
}

export function countWithTokenSidecar(
    text: string,
    getIdentity: () => string | undefined,
    encode: () => number,
): number {
    const pass = passScope.getStore();
    if (!pass?.open || countsByPath.get(pass.state.path) !== pass.state) return encode();
    const identity = getIdentity();
    if (!identity) return encode();
    const state = pass.state;
    if (state.identity !== identity || !state.table) {
        state.identity = identity;
        state.mtime = undefined;
        state.table = readTable(state, identity) ?? new Map();
    }
    const table = state.table;
    const key = hashString(text);
    const cached = table.get(key);
    if (cached !== undefined) {
        table.delete(key);
        table.set(key, cached);
        return cached;
    }
    const count = encode(); // If exact encoding throws, do not persist a fallback count.
    if (count <= 0xffffffff) {
        pass.encodedUnits += text.length;
        if (table.size === MAX_ENTRIES) {
            // Drop old entries in a batch so each miss doesn't scan past deleted entries.
            state.table = new Map([...table].slice(MAX_ENTRIES / 10));
        }
        state.table?.set(key, count);
    }
    return count;
}

/** Close the collection after the adapter has built (or refused) the request. */
export function finishTokenCountSidecar(served: boolean): void {
    const pass = passScope.getStore();
    if (!pass?.open) return;
    pass.open = false;
    const { state } = pass;
    if (!served || countsByPath.get(state.path) !== state) return;
    // Hundreds of thousands of encoded units were already tens of ms in a
    // mixed transcript. Don't serialize a sidecar for small prompt appends.
    state.writePending ||= pass.encodedUnits >= WRITE_UNITS;
    if (state.timer || (!state.writePending && !(state.mtime && Date.now() - state.mtime > DAY_MS)))
        return;
    state.timer = inRootAsyncContext(() =>
        setImmediate(() => {
            state.timer = undefined;
            if (countsByPath.get(state.path) !== state) return;
            if (state.writePending) {
                state.writePending = false;
                writeTable(state);
                return;
            }
            try {
                if (!ownsDirectory(state.directory) || !lstatSync(state.path).isFile()) return;
                const now = new Date();
                utimesSync(state.path, now, now);
                state.mtime = now.getTime();
            } catch {
                state.mtime = undefined;
            }
        }),
    );
    state.timer.unref();
}

export function removeTokenCountSidecar(sessionId: string, harness?: string): void {
    const directory = join(getMagicContextStorageDir(), "token-counts");
    let remove = false;
    try {
        remove = ownsDirectory(directory);
    } catch {
        // The folder may not have been created.
    }
    const owners =
        harness === undefined
            ? (["opencode", "opencode2", "pi", "omp", "antigravity"] as const)
            : [harness];
    for (const owner of owners) {
        const path = sidecarPath(directory, sessionId, owner);
        const retired = countsByPath.get(path);
        if (retired) {
            if (retired.timer) clearImmediate(retired.timer);
            retired.table = undefined;
        }
        countsByPath.delete(path);
        if (remove) removeFile(path);
    }
}

let lastSweep: { directory: string; at: number } | undefined;
export function sweepTokenCountSidecars(now = Date.now()): void {
    const directory = join(getMagicContextStorageDir(), "token-counts");
    if (lastSweep?.directory === directory && now - lastSweep.at < DAY_MS) return;
    lastSweep = { directory, at: now };
    try {
        if (!ownsDirectory(directory)) return;
        for (const entry of readdirSync(directory)) {
            if (!FILE_NAME.test(entry)) continue;
            const path = join(directory, entry);
            try {
                const stat = lstatSync(path);
                if (stat.isFile() && now - stat.mtimeMs > 30 * DAY_MS) removeFile(path);
            } catch {
                // Another process may have replaced or removed the file.
            }
        }
    } catch {
        // No cache directory or it cannot be accessed.
    }
}
