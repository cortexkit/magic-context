import * as fs from "node:fs";
import * as path from "node:path";
import { getMagicContextLogPath } from "./data-path";
import { sanitizeConfigValue, sanitizeDiagnosticText } from "./redaction";
import { stalePluginBuildDiagnostic } from "./stale-plugin-build";

const isTestEnv = process.env.NODE_ENV === "test";
const syncLogWrites = process.env.MAGIC_CONTEXT_LOG_SYNC === "1";

let buffer: string[] = [];
let flushTimer: ReturnType<typeof setTimeout> | null = null;
const FLUSH_INTERVAL_MS = 500;
const BUFFER_SIZE_LIMIT = 50;
const MAX_BUFFERED_BYTES = 1024 * 1024;
const EXIT_SCAN_BYTES = 2 * MAX_BUFFERED_BYTES;
const APPEND_OPTIONS = { encoding: "utf8", mode: 0o600, flag: "a" } as const;
let bufferedBytes = 0;
let droppedLines = 0;

interface AppendBatch {
    logFile: string;
    data: string;
    lines: string[];
    bytes: number;
    dropped: number;
    nextSize: number;
}

let pendingAppend: AppendBatch | null = null;
let followUpFlush = false;
let explicitFlushWaiters: Array<(written: boolean) => void> = [];

function boundBuffer(): void {
    while (bufferedBytes > MAX_BUFFERED_BYTES && buffer.length > 0) {
        bufferedBytes -= Buffer.byteLength(buffer.shift() ?? "");
        droppedLines++;
    }
}
const MAX_LOG_FILE_BYTES = 32 * 1024 * 1024;
const SIZE_CHECK_INTERVAL_FLUSHES = 64;

let activeLogFile: string | null = null;
let activeLogSize: number | null = null;
let flushesSinceSizeCheck = 0;

export interface LoggerDiagnostics {
    swallowedWriteCount: number;
    lastErrorMessage: string | null;
    lastErrorTime: string | null;
}

let swallowedWriteCount = 0;
let lastErrorMessage: string | null = null;
let lastErrorTime: string | null = null;

function recordSwallowedWrite(error: unknown): void {
    try {
        swallowedWriteCount++;
        lastErrorMessage = sanitizeDiagnosticText(
            error instanceof Error ? error.message : String(error),
        );
        lastErrorTime = new Date().toISOString();
    } catch {
        // Diagnostics must not make the logger throw either.
    }
}

function ensureDir(filePath: string): void {
    fs.mkdirSync(path.dirname(filePath), { recursive: true });
}

function isMissingFile(error: unknown): boolean {
    return (
        typeof error === "object" &&
        error !== null &&
        "code" in error &&
        (error as { code?: unknown }).code === "ENOENT"
    );
}

function getCurrentLogSize(logFile: string): number {
    if (
        activeLogFile === logFile &&
        activeLogSize !== null &&
        flushesSinceSizeCheck < SIZE_CHECK_INTERVAL_FLUSHES
    ) {
        return activeLogSize;
    }

    try {
        const stat = fs.statSync(logFile);
        if (!stat.isFile()) {
            throw new Error(`Magic Context log path is not a regular file: ${logFile}`);
        }
        // Logs can contain diagnostic context, so tighten files created by older
        // versions before copying or appending any new content.
        fs.chmodSync(logFile, 0o600);
        activeLogFile = logFile;
        activeLogSize = stat.size;
        flushesSinceSizeCheck = 0;
        return stat.size;
    } catch (error) {
        if (!isMissingFile(error)) throw error;
        activeLogFile = logFile;
        activeLogSize = 0;
        flushesSinceSizeCheck = 0;
        return 0;
    }
}

function capLogData(data: string): string {
    if (Buffer.byteLength(data) <= MAX_LOG_FILE_BYTES) return data;

    // A single diagnostic payload must not defeat the on-disk bound. Cutting a
    // Buffer can split UTF-8, so trim any replacement character expansion too.
    let bounded = Buffer.from(data).subarray(0, MAX_LOG_FILE_BYTES).toString("utf8");
    while (Buffer.byteLength(bounded) > MAX_LOG_FILE_BYTES) {
        bounded = bounded.slice(0, -1);
    }
    return bounded;
}

function writeBoundedPredecessor(logFile: string, predecessorPath: string, size: number): void {
    const predecessorFd = fs.openSync(predecessorPath, "w", 0o600);
    try {
        // `openSync(..., "w")` preserves an existing file's mode, so set it
        // before any copied diagnostic text reaches the predecessor.
        fs.fchmodSync(predecessorFd, 0o600);
        const bytesToCopy = Math.min(size, MAX_LOG_FILE_BYTES);
        const sourceFd = fs.openSync(logFile, "r");
        try {
            const chunk = Buffer.allocUnsafe(Math.min(64 * 1024, bytesToCopy));
            let remaining = bytesToCopy;
            let position = Math.max(0, size - bytesToCopy);
            while (remaining > 0) {
                const bytesRead = fs.readSync(
                    sourceFd,
                    chunk,
                    0,
                    Math.min(chunk.length, remaining),
                    position,
                );
                if (bytesRead === 0) break;
                fs.writeSync(predecessorFd, chunk, 0, bytesRead);
                remaining -= bytesRead;
                position += bytesRead;
            }
        } finally {
            fs.closeSync(sourceFd);
        }
    } finally {
        fs.closeSync(predecessorFd);
    }
}

function rotateLogFile(logFile: string, size: number): void {
    const predecessorPath = `${logFile}.1`;
    writeBoundedPredecessor(logFile, predecessorPath, size);
    // Keep the current inode in place so diagnostic readers can observe a
    // shorter log during rotation instead of seeing the path disappear.
    fs.truncateSync(logFile, 0);
    activeLogSize = 0;
    flushesSinceSizeCheck = 0;
}

function resetBuffer(): void {
    buffer = [];
    bufferedBytes = 0;
    droppedLines = 0;
}

function recordFailedAppend(error: unknown): void {
    activeLogFile = null;
    activeLogSize = null;
    flushesSinceSizeCheck = 0;
    recordSwallowedWrite(error);
    boundBuffer();
}

function recordSuccessfulAppend(logFile: string, nextSize: number): void {
    activeLogFile = logFile;
    activeLogSize = nextSize;
    flushesSinceSizeCheck++;
}

function finishAppend(batch: AppendBatch, error: unknown): void {
    pendingAppend = null;
    if (error) {
        buffer = batch.lines.concat(buffer);
        bufferedBytes += batch.bytes;
        droppedLines += batch.dropped;
        recordFailedAppend(error);
    } else {
        recordSuccessfulAppend(batch.logFile, batch.nextSize);
    }

    const next = followUpFlush;
    followUpFlush = false;
    if (explicitFlushWaiters.length > 0) {
        const waiters = explicitFlushWaiters;
        explicitFlushWaiters = [];
        const written = flush(true);
        for (const resolve of waiters) resolve(written);
    } else if (next) {
        flush(false);
    }
}

function flush(synchronous: boolean, allowRotation = true): boolean {
    if (flushTimer) {
        clearTimeout(flushTimer);
        flushTimer = null;
    }
    if (buffer.length === 0 && droppedLines === 0) return true;
    if (pendingAppend) {
        followUpFlush = true;
        return false;
    }
    const notice = droppedLines
        ? `[${new Date().toISOString()}] [magic-context][global] logger dropped ${droppedLines} ${droppedLines === 1 ? "line" : "lines"}: buffer exceeded ${MAX_BUFFERED_BYTES} bytes while writes were pending\n`
        : "";
    try {
        const data = capLogData(notice + buffer.join(""));
        const logFile = getMagicContextLogPath();
        ensureDir(logFile);
        let currentSize = getCurrentLogSize(logFile);
        const dataSize = Buffer.byteLength(data);
        if (allowRotation && currentSize > 0 && currentSize + dataSize > MAX_LOG_FILE_BYTES) {
            // Several processes share this file and each caches its size. A stale
            // cache must not rotate a file another process already rotated: that
            // second rotation would overwrite the full predecessor with the few
            // lines written since. Decide on the file's real size instead.
            flushesSinceSizeCheck = SIZE_CHECK_INTERVAL_FLUSHES;
            currentSize = getCurrentLogSize(logFile);
            if (currentSize > 0 && currentSize + dataSize > MAX_LOG_FILE_BYTES) {
                rotateLogFile(logFile, currentSize);
                currentSize = 0;
            }
        }
        const nextSize = currentSize + dataSize;
        if (synchronous) {
            fs.appendFileSync(logFile, data, APPEND_OPTIONS);
            resetBuffer();
            recordSuccessfulAppend(logFile, nextSize);
        } else {
            const batch = {
                logFile,
                data,
                lines: buffer,
                bytes: bufferedBytes,
                dropped: droppedLines,
                nextSize,
            };
            pendingAppend = batch;
            resetBuffer();
            try {
                fs.appendFile(logFile, data, APPEND_OPTIONS, (error) => finishAppend(batch, error));
            } catch (error) {
                finishAppend(batch, error);
            }
        }
    } catch (error) {
        recordFailedAppend(error);
        return false;
    }
    return true;
}

function tailContainsBatch(logFile: string, data: Buffer): boolean {
    try {
        const fd = fs.openSync(logFile, fs.constants.O_RDONLY | fs.constants.O_NONBLOCK);
        try {
            const stat = fs.fstatSync(fd);
            if (!stat.isFile() || stat.size < data.length) return false;
            const tail = Buffer.allocUnsafe(Math.min(stat.size, EXIT_SCAN_BYTES));
            const start = stat.size - tail.length;
            let read = 0;
            while (read < tail.length) {
                const count = fs.readSync(fd, tail, read, tail.length - read, start + read);
                if (count === 0) break;
                read += count;
            }
            return tail.subarray(0, read).includes(data);
        } finally {
            fs.closeSync(fd);
        }
    } catch {
        return false;
    }
}

function flushAtExit(): void {
    const batch = pendingAppend;
    if (!batch) {
        flush(true);
        return;
    }

    // The asynchronous write can complete before its callback runs. If it
    // completes after this check, the log can contain two copies of the batch.
    const data = Buffer.from(batch.data);
    if (!tailContainsBatch(batch.logFile, data) && !tailContainsBatch(`${batch.logFile}.1`, data)) {
        try {
            ensureDir(batch.logFile);
            fs.appendFileSync(batch.logFile, batch.data, APPEND_OPTIONS);
        } catch (error) {
            recordFailedAppend(error);
        }
    }

    pendingAppend = null;
    // An asynchronous append can write to the file after this check. Do not truncate the file.
    flush(true, false);
}

function scheduleFlush(): void {
    if (flushTimer) return;
    flushTimer = setTimeout(() => {
        flushTimer = null;
        flush(false);
    }, FLUSH_INTERVAL_MS);
}

function appendLine(line: string): void {
    buffer.push(line);
    bufferedBytes += Buffer.byteLength(line);
    boundBuffer();
    if (syncLogWrites || buffer.length >= BUFFER_SIZE_LIMIT) flush(syncLogWrites);
    else scheduleFlush();
}

// Set inside a worker thread so its lines reach the main thread's log file. The
// log path depends on which host (OpenCode or Pi) the main thread registered,
// and only the main thread's buffer and flush timer write that file.
let lineForwarder: ((line: string) => void) | null = null;

/**
 * Hand every formatted log line to `forward` instead of this thread's buffer.
 * Pass null to log locally again.
 */
export function setLogLineForwarder(forward: ((line: string) => void) | null): void {
    lineForwarder = forward;
}

/** Append a line formatted by `log` on another thread, keeping its timestamp. */
export function writeForwardedLogLine(line: string): void {
    if (isTestEnv) return;
    try {
        appendLine(line);
    } catch {
        // Intentional: logging must never throw
    }
}

export function log(message: string, data?: unknown): void {
    try {
        let diagnostic = stalePluginBuildDiagnostic(data);
        if (diagnostic === undefined) diagnostic = stalePluginBuildDiagnostic(message);
        if (diagnostic === null) return;
        if (diagnostic !== undefined) {
            message = diagnostic;
            data = undefined;
        }
        if (isTestEnv) return;
        const timestamp = new Date().toISOString();
        const serialized =
            data === undefined
                ? ""
                : data instanceof Error
                  ? ` ${sanitizeDiagnosticText(
                        `${data.message}${data.stack ? `\n${data.stack}` : ""}`,
                    )}`
                  : ` ${JSON.stringify(sanitizeConfigValue(data))}`;
        const line = `[${timestamp}] ${sanitizeDiagnosticText(message)}${serialized}\n`;
        if (lineForwarder) {
            lineForwarder(line);
            return;
        }
        appendLine(line);
    } catch {
        // Intentional: logging must never throw
    }
}

export function sessionLog(sessionId: string, message: string, data?: unknown): void {
    log(`[magic-context][${sessionId}] ${message}`, data);
}

export function getLoggerDiagnostics(): LoggerDiagnostics {
    return {
        swallowedWriteCount,
        lastErrorMessage,
        lastErrorTime,
    };
}

/** Wait for the current append, then write the buffer. Return false on a write error. */
export async function flushLogger(): Promise<boolean> {
    if (!pendingAppend) return flush(true);
    return new Promise((resolve) => explicitFlushWaiters.push(resolve));
}

/**
 * Resolve the current log file path. The path is harness-aware (see
 * {@link getMagicContextLogPath}) and re-evaluated on every call, so callers
 * who format diagnostic output with this value always see the path the next
 * flush will actually use.
 */
export function getLogFilePath(): string {
    return getMagicContextLogPath();
}

if (!isTestEnv) {
    process.on("exit", flushAtExit);
}
