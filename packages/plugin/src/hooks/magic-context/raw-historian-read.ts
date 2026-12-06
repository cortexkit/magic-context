import { createReusableWorkerScope } from "../../shared/reusable-worker";
import { markHostUnservedRow } from "./host-served-rows";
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

export type HistorianRead =
    | { kind: "ids"; ordinals: number[] }
    | {
          kind: "validation";
          snapshot: ProtectedTailBoundarySnapshot;
          offset: number;
          currentContextLimit?: number;
      }
    | { kind: "chunk"; args: Tail<Parameters<typeof readSessionChunk>> };

type Tail<T> = T extends [unknown, ...infer Rest] ? Rest : never;

interface WireLine extends SessionChunkLine {
    unserved: boolean;
}

export type WireChunk = Omit<SessionChunk, "inputDigests" | "lines" | "filteredNoiseLines"> & {
    inputDigests?: Array<[number, string]>;
    lines: WireLine[];
    filteredNoiseLines?: WireLine[];
};

export type HistorianReply =
    | { kind: "ids"; ids: Array<[number, string | null]> }
    | { kind: "validation"; result: BoundarySnapshotValidationResult }
    | { kind: "chunk"; chunk: WireChunk };

export function decodeHistorianChunk(wire: WireChunk): SessionChunk {
    const { inputDigests, lines, filteredNoiseLines, ...chunk } = wire;
    const line = ({ unserved, commitHashes, ...fields }: WireLine): SessionChunkLine => {
        Object.defineProperty(fields, "commitHashes", { value: commitHashes });
        if (unserved) markHostUnservedRow(fields);
        return fields;
    };
    return {
        ...chunk,
        lines: lines.map(line),
        ...(inputDigests ? { inputDigests: new Map(inputDigests) } : {}),
        ...(filteredNoiseLines ? { filteredNoiseLines: filteredNoiseLines.map(line) } : {}),
    };
}

type NotReady = {
    kind: "not-ready";
    reason: "read-outstanding" | "worker-failed" | "pass-cap" | "source-changed" | "cancelled";
};

type Revision = { store: string; connection: symbol; version: number };

function sameRevision(a: Revision, b: Revision): boolean {
    return a.store === b.store && a.connection === b.connection && a.version === b.version;
}

export function createV2HistorianReader(
    revision: (path: string) => Revision,
    isDisposed: () => boolean = () => false,
) {
    const workers = createReusableWorkerScope();
    const deferrals = new Map<string, number>();
    let active:
        | {
              sessionId: string;
              controller: AbortController;
              passes: number;
              cancel: (answer: NotReady) => void;
              joined: Promise<void>;
          }
        | undefined;
    let stopped: Promise<void> | undefined;

    function cancel(reason: NotReady["reason"]): void {
        active?.cancel({ kind: "not-ready", reason });
        active?.controller.abort();
    }

    return {
        capture(path: string): Revision | undefined {
            try {
                if (!stopped && !isDisposed()) return revision(path);
            } catch {
                return undefined;
            }
        },
        async read(
            path: string,
            sessionId: string,
            read: HistorianRead,
            isCurrent: () => boolean,
            expected?: Revision,
        ): Promise<HistorianReply | NotReady> {
            if (stopped || isDisposed() || !isCurrent())
                return { kind: "not-ready", reason: "cancelled" };
            if (active) return { kind: "not-ready", reason: "read-outstanding" };
            let before: Revision;
            try {
                before = revision(path);
            } catch {
                return { kind: "not-ready", reason: "worker-failed" };
            }
            if (expected && !sameRevision(expected, before))
                return { kind: "not-ready", reason: "source-changed" };
            const controller = new AbortController();
            let settle: (answer: NotReady) => void = () => {};
            const cancelled = new Promise<NotReady>((resolve) => {
                settle = resolve;
            });
            const result = runSessionWarmupWorker(
                { path, sessionId, harness: "opencode2", v2HistorianRead: read },
                { signal: controller.signal, resultMs: RESULT_MS, scope: workers },
            );
            const release = () => {
                active = undefined;
            };
            const joined = result.then(release, release);
            active = { sessionId, controller, passes: 0, cancel: settle, joined };
            try {
                const answer = await Promise.race([result, cancelled]);
                if (stopped || isDisposed() || !isCurrent())
                    return { kind: "not-ready", reason: "cancelled" };
                if ("kind" in answer) return answer;
                if (!("v2Historian" in answer))
                    return { kind: "not-ready", reason: "worker-failed" };
                const after = revision(path);
                // SQLite versions are comparable only on the same reader connection.
                if (!sameRevision(before, after) || answer.store !== before.store)
                    return { kind: "not-ready", reason: "source-changed" };
                const reply = JSON.parse(answer.v2Historian) as HistorianReply;
                return reply.kind === read.kind
                    ? reply
                    : { kind: "not-ready", reason: "worker-failed" };
            } catch {
                return { kind: "not-ready", reason: "worker-failed" };
            }
        },
        notePass(sessionId: string): void {
            if (active?.sessionId === sessionId && ++active.passes === PASS_CAP) cancel("pass-cap");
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
            if (active?.sessionId === sessionId) cancel("cancelled");
        },
        stop(): Promise<void> {
            if (stopped) return stopped;
            const joined = active?.joined;
            cancel("cancelled");
            deferrals.clear();
            stopped = Promise.resolve(joined).then(() => workers.stop());
            return stopped;
        },
    };
}

export type V2HistorianReader = ReturnType<typeof createV2HistorianReader>;
