import { createReusableWorkerScope } from "../../shared/reusable-worker";
import { isHostUnservedRow, markHostUnservedRow } from "./host-served-rows";
import type {
    BoundarySnapshotValidationResult,
    ProtectedTailBoundarySnapshot,
} from "./protected-tail-boundary";
import { runSessionWarmupWorker } from "./raw-ordinal-warmup";
import type { readSessionChunk, SessionChunk } from "./read-session-chunk";
import type { SessionChunkLine } from "./read-session-formatting";

const RESULT_MS = 20_000;
const PASS_CAP = 6;
const DEFER_CAP = 3;

export interface HistorianRead {
    kind: "validated-chunk";
    snapshot: ProtectedTailBoundarySnapshot;
    offset: number;
    currentContextLimit?: number;
    args: Tail<Parameters<typeof readSessionChunk>>;
}

type Tail<T> = T extends [unknown, ...infer Rest] ? Rest : never;

interface WireLine extends SessionChunkLine {
    unserved: boolean;
}

export type WireChunk = Omit<SessionChunk, "inputDigests" | "lines" | "filteredNoiseLines"> & {
    inputDigests?: Array<[number, string]>;
    lines: WireLine[];
    filteredNoiseLines?: WireLine[];
};

export type HistorianReply = { kind: "validated-chunk" } & (
    | { chunk: WireChunk }
    | { result: BoundarySnapshotValidationResult }
);

/** Preserve publication digests and evidence that ordinary chunk JSON omits. */
export function encodeHistorianChunk(
    chunk: SessionChunk,
    includePrintedBlocks: boolean,
): WireChunk {
    const line = (value: SessionChunkLine): WireLine => ({
        ...value,
        commitHashes: value.commitHashes,
        unserved: isHostUnservedRow(value),
    });
    return {
        ...chunk,
        lines: chunk.lines.map(line),
        filteredNoiseLines: chunk.filteredNoiseLines?.map(line),
        inputDigests: chunk.inputDigests && [...chunk.inputDigests],
        printedBlocks: includePrintedBlocks ? chunk.printedBlocks : undefined,
    };
}

export function decodeHistorianChunk(wire: WireChunk): SessionChunk {
    const { inputDigests, lines, filteredNoiseLines, printedBlocks, ...chunk } = wire;
    const line = ({ unserved, commitHashes, ...fields }: WireLine): SessionChunkLine => {
        Object.defineProperty(fields, "commitHashes", { value: commitHashes });
        if (unserved) markHostUnservedRow(fields);
        return fields;
    };
    const decoded: SessionChunk = {
        ...chunk,
        lines: lines.map(line),
        ...(inputDigests ? { inputDigests: new Map(inputDigests) } : {}),
        ...(filteredNoiseLines ? { filteredNoiseLines: filteredNoiseLines.map(line) } : {}),
    };
    if (printedBlocks) Object.defineProperty(decoded, "printedBlocks", { value: printedBlocks });
    return decoded;
}

export type HistorianReadCause = "row-limit" | "byte-limit" | "reply-size" | "deadline" | "crash";

type NotReady = {
    kind: "not-ready";
    reason: "worker-failed" | "pass-cap" | "cancelled";
    cause?: HistorianReadCause;
};

function unavailable(cause: HistorianReadCause): NotReady {
    return { kind: "not-ready", reason: "worker-failed", cause };
}

export function createV2HistorianReader(isDisposed: () => boolean = () => false) {
    const workers = createReusableWorkerScope();
    const deferrals = new Map<string, number>();
    type Request = {
        sessionId: string;
        passes: number;
        cancel: (answer: NotReady) => void;
        joined: Promise<void>;
    };
    const active = new Set<Request>();
    let stopped: Promise<void> | undefined;

    return {
        async read(
            path: string,
            sessionId: string,
            read: HistorianRead,
            isCurrent: () => boolean,
        ): Promise<HistorianReply | NotReady> {
            if (stopped || isDisposed() || !isCurrent())
                return { kind: "not-ready", reason: "cancelled" };
            const controller = new AbortController();
            let finishCancellation!: (answer: NotReady) => void;
            const cancelled = new Promise<NotReady>((resolve) => {
                finishCancellation = resolve;
            });
            const cancel = (answer: NotReady) => {
                finishCancellation(answer);
                controller.abort();
            };
            // The per-request budget includes time in the worker's FIFO queue.
            const timer = setTimeout(() => cancel(unavailable("deadline")), RESULT_MS);
            timer.unref();
            const result = runSessionWarmupWorker(
                { path, sessionId, harness: "opencode2", v2HistorianRead: read },
                { signal: controller.signal, resultMs: RESULT_MS, scope: workers },
            );
            const release = () => {
                active.delete(request);
            };
            const joined = result.then(release, release);
            const request = { sessionId, passes: 0, cancel, joined };
            active.add(request);
            try {
                const answer = await Promise.race([result, cancelled]);
                if (stopped || isDisposed() || !isCurrent())
                    return { kind: "not-ready", reason: "cancelled" };
                if ("kind" in answer) return answer;
                if (!("v2Historian" in answer)) {
                    if ("failure" in answer) {
                        if (answer.failure === "not-accepted" || answer.failure === "no-result")
                            return unavailable("deadline");
                        if (
                            answer.code === "row-limit" ||
                            answer.code === "byte-limit" ||
                            answer.code === "reply-size"
                        )
                            return unavailable(answer.code);
                    }
                    return unavailable("crash");
                }
                const reply = JSON.parse(answer.v2Historian) as HistorianReply;
                return reply.kind === read.kind ? reply : unavailable("crash");
            } catch {
                return unavailable("crash");
            } finally {
                clearTimeout(timer);
            }
        },
        notePass(sessionId: string): void {
            for (const request of active) {
                if (request.sessionId === sessionId && ++request.passes === PASS_CAP)
                    request.cancel({ kind: "not-ready", reason: "pass-cap" });
            }
        },
        defer(sessionId: string): void {
            if (stopped || isDisposed()) return;
            deferrals.set(sessionId, Math.min(DEFER_CAP, (deferrals.get(sessionId) ?? 0) + 1));
        },
        useFallback(sessionId: string): boolean {
            if (deferrals.get(sessionId) !== DEFER_CAP) return false;
            deferrals.delete(sessionId);
            return true;
        },
        progress(sessionId: string): void {
            deferrals.delete(sessionId);
        },
        forget(sessionId: string): void {
            deferrals.delete(sessionId);
            for (const request of active) {
                if (request.sessionId === sessionId)
                    request.cancel({ kind: "not-ready", reason: "cancelled" });
            }
        },
        stop(): Promise<void> {
            if (stopped) return stopped;
            const pending = [...active];
            for (const request of pending)
                request.cancel({ kind: "not-ready", reason: "cancelled" });
            deferrals.clear();
            stopped = Promise.all(pending.map((request) => request.joined)).then(() =>
                workers.stop(),
            );
            return stopped;
        },
    };
}

export type V2HistorianReader = ReturnType<typeof createV2HistorianReader>;
