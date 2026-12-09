import { parentPort, workerData } from "node:worker_threads";
import { V2StoreReader } from "../../v2/store-reader";
import type { HistorianRead } from "./raw-historian-read";
import { readV2Historian } from "./raw-historian-worker-read";

const { path, sessionId, request, barrier } = workerData as {
    path: string;
    sessionId: string;
    request: HistorianRead;
    barrier: SharedArrayBuffer;
};
const gate = new Int32Array(barrier);
const page = V2StoreReader.prototype.messagePage;
let reached = false;
V2StoreReader.prototype.messagePage = function (...args) {
    const value = page.apply(this, args);
    if (!reached) {
        reached = true;
        parentPort?.postMessage({ kind: "snapshot-open" });
        if (Atomics.wait(gate, 0, 0, 5_000) === "timed-out") throw new Error("No fixture write");
    }
    return value;
};
try {
    parentPort?.postMessage({
        kind: "reply",
        reply: JSON.parse(readV2Historian(path, sessionId, request).payload),
    });
} catch (error) {
    parentPort?.postMessage({ kind: "error", error: String(error) });
} finally {
    parentPort?.close();
}
