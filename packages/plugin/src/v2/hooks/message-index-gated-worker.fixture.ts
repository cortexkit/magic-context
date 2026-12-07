import { setTimeout as delay } from "node:timers/promises";
import {
    runChunkEmbeddingWriter,
    type WriterJob,
} from "../../features/magic-context/chunk-embedding-worker-job";
import { serveWorkerJobs } from "../../shared/reusable-worker-entry";

const GATE_MS = 5_000;

serveWorkerJobs<WriterJob & { gate: SharedArrayBuffer }>((data, port) => {
    const gate = new Int32Array(data.gate);
    const signal = (slot: number) => {
        Atomics.store(gate, slot, 1);
        Atomics.notify(gate, slot);
    };
    runChunkEmbeddingWriter(data, port, (input) => ({
        async projected(current) {
            if (gate.length <= 2) return;
            signal(2);
            const deadline = performance.now() + GATE_MS;
            while (!Atomics.load(gate, 1) && current() && performance.now() < deadline)
                await delay(1);
        },
        admitting() {
            if (gate.length > 3 && Atomics.load(new Int32Array(input.indexCoordination), 0))
                signal(3);
        },
        began() {
            signal(0);
            Atomics.wait(gate, 1, 0, GATE_MS);
        },
    }));
}, false);
