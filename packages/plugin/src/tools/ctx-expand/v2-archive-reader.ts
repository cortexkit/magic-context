import { type MessagePort, Worker } from "node:worker_threads";
import { formatExpandRange } from "../../hooks/magic-context/expand-range-output";

import { registerExitAbort } from "../../shared/exit-abort-registry";
import type { ToolExpansionMap } from "../../shared/historian-tool-template";
import { inRootAsyncContext } from "../../shared/sqlite";
import { createWorkerShutdown, type WorkerShutdown } from "../../shared/worker-shutdown";

type ArchiveRead =
    | {
          kind: "archive";
          start: number;
          end: number;
          tokenBudget: number;
          archiveOnly: boolean;
          liveTailAfter?: number;
          closed: boolean;
      }
    | { kind: "tag"; tag: number }
    | { kind: "message"; message: number; tokenBudget: number; closed: boolean }
    | {
          kind: "range";
          start: number;
          end: number;
          requestedEnd: number;
          tokenBudget: number;
          liveTailAfter?: number;
          closed: boolean;
      }
    | {
          kind: "verbose";
          start: number;
          end: number;
          tokenBudget: number;
          expandTools?: ToolExpansionMap;
          liveTailAfter?: number;
          closed: boolean;
      };

interface Request {
    kind: "v2-archive-read";
    id: number;
    path: string;
    rawPath: string;
    sessionId: string;
    read: ArchiveRead;
}

type Reply =
    | { kind: "v2-archive-ready" }
    | { kind: "v2-archive-result"; id: number; text: string | null; error?: string };

interface Pending {
    resolve(text: string | null): void;
    reject(error: Error): void;
    timer: ReturnType<typeof setTimeout>;
}

let worker: Worker | undefined;
let shutdown: WorkerShutdown | undefined;
let ready: Promise<void> | undefined;
let idle: ReturnType<typeof setTimeout> | undefined;
let startingTimer: ReturnType<typeof setTimeout> | undefined;
let rejectStart: ((error: Error) => void) | undefined;
let nextId = 0;
let exitRegistered = false;
const pending = new Map<number, Pending>();

/** Drop the reader and its revision-bound anchors on shutdown or worker failure. */
export async function stopV2ArchiveReader(): Promise<void> {
    const closing = shutdown;
    worker = undefined;
    shutdown = undefined;
    ready = undefined;
    clearTimeout(idle);
    clearTimeout(startingTimer);
    rejectStart?.(new Error("Search archive worker unavailable: reader stopped"));
    rejectStart = undefined;
    for (const item of pending.values()) {
        clearTimeout(item.timer);
        item.reject(new Error("Search archive worker unavailable: reader stopped"));
    }
    pending.clear();
    await closing?.close();
}

function start(): Promise<void> {
    if (ready) return ready;
    if (!exitRegistered) {
        exitRegistered = true;
        const controller = new AbortController();
        controller.signal.addEventListener(
            "abort",
            () => {
                void stopV2ArchiveReader();
            },
            { once: true },
        );
        registerExitAbort(controller);
    }
    ready = new Promise<void>((resolve, reject) => {
        rejectStart = reject;
        const entry = new URL(
            import.meta.url.endsWith(".ts")
                ? "../../hooks/magic-context/raw-ordinal-warmup-worker.ts"
                : "./raw-ordinal-warmup-worker.js",
            import.meta.url,
        );
        const current = inRootAsyncContext(
            () => new Worker(entry, { workerData: { v2ArchiveReader: true } }),
        );
        worker = current;
        shutdown = createWorkerShutdown(current, "v2-archive-reader", 2_000);
        current.unref();
        const fail = (detail: string) => {
            if (worker !== current) return;
            clearTimeout(startingTimer);
            reject(new Error(`Search archive worker unavailable: ${detail}`));
            void stopV2ArchiveReader();
        };
        startingTimer = setTimeout(() => fail("reader did not start"), 10_000);
        startingTimer.unref?.();
        current.on("error", (error) => fail(String(error)));
        current.on("exit", (code) => fail(`exit code ${code}`));
        current.on("message", (reply: Reply) => {
            if (worker !== current) return;
            if (reply.kind === "v2-archive-ready") {
                clearTimeout(startingTimer);
                rejectStart = undefined;
                resolve();
            } else if (reply.kind === "v2-archive-result") {
                const item = pending.get(reply.id);
                if (!item) return;
                pending.delete(reply.id);
                clearTimeout(item.timer);
                if (reply.error)
                    item.reject(new Error(`Search archive worker unavailable: ${reply.error}`));
                else item.resolve(reply.text);
                if (pending.size === 0) {
                    idle = inRootAsyncContext(() =>
                        setTimeout(() => {
                            void stopV2ArchiveReader();
                        }, 60_000),
                    );
                    idle.unref?.();
                }
            }
        });
    });
    return ready;
}

/** A persistent read-only worker amortizes cold seq indexing across expansions. */
export async function readV2ArchiveOffThread(
    path: string,
    rawPath: string,
    sessionId: string,
    read: ArchiveRead,
): Promise<string | null> {
    try {
        clearTimeout(idle);
        await start();
        const current = worker;
        if (!current) throw new Error("Search archive worker unavailable: reader stopped");
        return await new Promise<string | null>((resolve, reject) => {
            const id = ++nextId;
            const timer = setTimeout(() => {
                void stopV2ArchiveReader();
            }, 10 * 60_000);
            timer.unref?.();
            pending.set(id, { resolve, reject, timer });
            try {
                current.postMessage({
                    kind: "v2-archive-read",
                    id,
                    path,
                    rawPath,
                    sessionId,
                    read,
                } satisfies Request);
            } catch {
                void stopV2ArchiveReader();
            }
        });
    } catch (error) {
        await stopV2ArchiveReader();
        if (
            error instanceof Error &&
            error.message.startsWith("Search archive worker unavailable:")
        )
            throw error;
        throw new Error(`Search archive worker unavailable: ${String(error)}`);
    }
}

/** Worker-side only. The store-reader pool stays open across requests;
 * each request opens the search archive and tag database read-only. */
export async function serveV2ArchiveReads(
    port: MessagePort,
    openConnections: Set<{ close(): void }>,
): Promise<void> {
    const [
        { Database },
        { V2StoreReaderPool },
        { createV2RawMessageReader, createV2RawMessageProvider },
        { setBoundedRawMessageProvider },
        { renderItemByTag, renderMessageByOrdinal, renderVerboseRangeForTool },
        { renderSearchArchive },
        { createV2RecoveryAttachments },
        { readV2ExpandRange },
    ] = await Promise.all([
        import("../../shared/sqlite"),
        import("../../v2/store-reader"),
        import("../../v2/hooks/store"),
        import("../../hooks/magic-context/read-session-chunk"),
        import("./render"),
        import("./search-archive"),
        import("../../v2/hooks/expand-attachments"),
        import("../../v2/hooks/expand-range"),
    ]);
    const pool = new V2StoreReaderPool();
    openConnections.add(pool);
    port.on("message", (request: Request) => {
        if (request.kind !== "v2-archive-read") return;
        let db: InstanceType<typeof Database> | undefined;
        let unregister: (() => void) | undefined;
        let rawReader: ReturnType<typeof pool.open> | undefined;
        let reply: Reply;
        try {
            db = new Database(request.path, { readonly: true, fileMustExist: true });
            openConnections.add(db);
            db.exec("PRAGMA busy_timeout = 250");
            const raw = pool.open(request.rawPath);
            rawReader = raw;
            const reader = createV2RawMessageReader(
                () => raw,
                undefined,
                () => {},
            );
            const attachments = createV2RecoveryAttachments(raw);
            unregister = setBoundedRawMessageProvider(
                request.sessionId,
                createV2RawMessageProvider(reader, request.sessionId),
            );
            const read = request.read;
            let text: string | null;
            if (read.kind === "tag") {
                text = renderItemByTag(db, request.sessionId, read.tag, "part", attachments);
            } else {
                const start = read.kind === "message" ? read.message : read.start;
                const end = read.kind === "message" ? read.message : read.end;
                text = renderSearchArchive(
                    db,
                    request.sessionId,
                    start,
                    end,
                    read.tokenBudget,
                    read.kind === "archive" && read.archiveOnly,
                    () => reader.ordinalMapForRange(request.sessionId, start, end),
                    read.kind === "message" ? undefined : read.liveTailAfter,
                    read.closed,
                );
                if (text === null && read.kind === "message") {
                    text = renderMessageByOrdinal(request.sessionId, read.message, attachments);
                } else if (text === null && read.kind === "verbose") {
                    text = renderVerboseRangeForTool(
                        request.sessionId,
                        start,
                        end,
                        read.tokenBudget,
                        read.expandTools,
                        attachments,
                    );
                } else if (text === null && read.kind === "range") {
                    const { chunk, recovered } = readV2ExpandRange(
                        raw,
                        request.sessionId,
                        start,
                        end,
                        read.tokenBudget,
                    );
                    text = [
                        formatExpandRange(chunk, start, read.requestedEnd, end, read.tokenBudget),
                        ...recovered,
                    ].join("\n\n");
                }
            }
            reply = { kind: "v2-archive-result", id: request.id, text };
        } catch (error) {
            reply = { kind: "v2-archive-result", id: request.id, text: null, error: String(error) };
        } finally {
            unregister?.();
            rawReader?.close();
            if (db) openConnections.delete(db);
            db?.close();
        }
        port.postMessage(reply);
    });
    port.postMessage({ kind: "v2-archive-ready" } satisfies Reply);
}
