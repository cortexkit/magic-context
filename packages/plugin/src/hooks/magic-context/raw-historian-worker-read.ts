import { createV2RawMessageProvider, createV2RawMessageReader } from "../../v2/hooks/store";
import { V2StoreReader } from "../../v2/store-reader";
import { isHostUnservedRow } from "./host-served-rows";
import { validateBoundarySnapshotFromSource } from "./protected-tail-boundary";
import type { HistorianRead, HistorianReply } from "./raw-historian-read";
import {
    readRawSessionMessageIdOrdinalsForRange,
    readSessionChunk,
    setBoundedRawMessageProvider,
    visitRawSessionMessages,
} from "./read-session-chunk";
import type { SessionChunkLine } from "./read-session-formatting";
import { computeRawRangeFingerprint } from "./read-session-true-raw-tokens";

const MAX_READ_ROWS = 4096;
const MAX_READ_BYTES = 128 * 1024 * 1024;
const MAX_HISTORIAN_REPLY_BYTES = 4 * 1024 * 1024;
// Check cancellation between small pages, also for large tool outputs.
const READ_PAGE_ROWS = 16;

export function readV2Historian(
    path: string,
    sessionId: string,
    read: HistorianRead,
    cancellation?: Int32Array,
): { payload: string } {
    const check = () => {
        if (cancellation && Atomics.load(cancellation, 0) !== 0)
            throw new Error("Historian read stopped");
    };
    check();
    const raw = new V2StoreReader(path);
    try {
        const reader = createV2RawMessageReader(
            () => raw,
            undefined,
            () => {},
        );
        const provider = createV2RawMessageProvider(reader, sessionId);
        let rows = 0;
        let bytes = 0;
        let materializingChunk = read.kind === "chunk";
        const readPage = provider.readMessagePage;
        provider.readMessagePage = (after, limit, through, anchor) => {
            check();
            const page = readPage(after, Math.min(limit, READ_PAGE_ROWS), through, anchor);
            if (!materializingChunk) return page;
            rows += page.length;
            if (rows > MAX_READ_ROWS)
                throw Object.assign(new Error("Historian read exceeds its row limit"), {
                    code: "row-limit",
                });
            for (const message of page) {
                bytes += Buffer.byteLength(JSON.stringify(message));
                if (bytes > MAX_READ_BYTES)
                    throw Object.assign(new Error("Historian read exceeds its byte limit"), {
                        code: "byte-limit",
                    });
            }
            return page;
        };
        const idAt = (ordinal: number) =>
            readRawSessionMessageIdOrdinalsForRange(sessionId, ordinal, ordinal).keys().next()
                .value ?? null;
        const unregister = setBoundedRawMessageProvider(sessionId, provider);
        try {
            const result = raw.withReadSnapshot((): HistorianReply => {
                if (read.kind !== "chunk") {
                    const { snapshot, currentContextLimit, offset } = read;
                    const result =
                        !snapshot.rawRangeFingerprint && read.kind === "validated-chunk"
                            ? { ok: true }
                            : validateBoundarySnapshotFromSource(snapshot, {
                                  currentContextLimit,
                                  count: provider.getMessageCount,
                                  idAt,
                                  offset: () => offset,
                                  fingerprint: () => {
                                      const pieces: string[] = [];
                                      visitRawSessionMessages(
                                          sessionId,
                                          snapshot.offset,
                                          snapshot.eligibleEndOrdinal - 1,
                                          (message) => {
                                              pieces.push(
                                                  computeRawRangeFingerprint(
                                                      [message],
                                                      snapshot.offset,
                                                      snapshot.eligibleEndOrdinal,
                                                  ),
                                              );
                                              return true;
                                          },
                                          { pageSize: READ_PAGE_ROWS },
                                      );
                                      return pieces.join("|");
                                  },
                              });
                    if (read.kind === "validation") return { kind: "validation", result };
                    if (!result.ok) return { kind: "validated-chunk", result };
                    materializingChunk = true;
                }
                const chunk = readSessionChunk(sessionId, ...read.args);
                const line = (value: SessionChunkLine) => ({
                    ...value,
                    commitHashes: value.commitHashes,
                    unserved: isHostUnservedRow(value),
                });
                const wireChunk = {
                    ...chunk,
                    lines: chunk.lines.map(line),
                    filteredNoiseLines: chunk.filteredNoiseLines?.map(line),
                    inputDigests: chunk.inputDigests && [...chunk.inputDigests],
                };
                return read.kind === "chunk"
                    ? { kind: "chunk", chunk: wireChunk }
                    : { kind: "validated-chunk", chunk: wireChunk };
            });
            check();
            const payload = JSON.stringify(result);
            if (Buffer.byteLength(payload) > MAX_HISTORIAN_REPLY_BYTES)
                throw Object.assign(new Error("Historian reply exceeds its byte limit"), {
                    code: "reply-size",
                });
            return { payload };
        } finally {
            unregister();
        }
    } finally {
        raw.close();
    }
}
