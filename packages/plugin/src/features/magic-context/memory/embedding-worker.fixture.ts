import { createRequire } from "node:module";
import { parentPort, workerData } from "node:worker_threads";
import { serveEmbeddingWorker } from "./embedding-worker-loop";

const nativeEnv = workerData.probeAddon
    ? createRequire(import.meta.url)(workerData.probeAddon).readNativeEnv()
    : undefined;

/** Blocks this thread without using the CPU, like a native call the worker cannot leave. */
function blockFor(ms: number): void {
    Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
}

// Serves requests through the production worker loop with a stand-in model, so
// the client's transport and stop protocol run against the real worker logic.
// `boundaryProbe` switches to production batching (two texts per call): each
// call reports its texts to the parent and then blocks for 150 ms.
const boundaryProbe = workerData.boundaryProbe === true;
const cancellationProbe = workerData.cancellationProbe === true;
if (parentPort) {
    const port = parentPort;
    const inference = Promise.withResolvers<void>();
    const exit = Promise.withResolvers<void>();
    const blockedCall = workerData.blockedCall as Int32Array | undefined;
    const release = cancellationProbe ? Promise.withResolvers<void>() : undefined;
    let inferences = 0;
    if (release) {
        // Release the first batch only after the cancel has had a chance to cross the port.
        port.on("message", (message) => {
            if (message.texts?.[0] === "release") release.resolve();
        });
    }
    serveEmbeddingWorker(
        {
            on: (event, receive) =>
                port.on(event, (message) => {
                    if (message.fixture === "finish-inference") inference.resolve();
                    else if (message.fixture === "exit") exit.resolve();
                    else {
                        if (workerData.observeRequests && message.texts?.[0]) {
                            port.postMessage({ probe: `received:${message.texts[0]}` });
                        }
                        receive(message);
                    }
                }),
            postMessage: (message, transfer) => port.postMessage(message, transfer),
        },
        {
            initialize: async () => true,
            getLastFailureReason: () => null,
            dispose: async () => {},
            embedBatch: async (texts) => {
                if (release) {
                    const inference = ++inferences;
                    if (texts[0] === "hold") await release.promise;
                    return texts.map(() => new Float32Array([inference]));
                }
                if (boundaryProbe) {
                    port.postMessage({ probe: "batch", texts });
                    blockFor(150);
                    return texts.map((text) => new Float32Array([text.length]));
                }
                if (texts[0] === "crash") process.exit(7);
                if (texts[0]?.startsWith("hang")) {
                    port.postMessage({ probe: texts[0] });
                    return new Promise(() => {});
                }
                if (texts[0] === "hold-inference") {
                    port.postMessage({ probe: "inference-entered" });
                    await inference.promise;
                }
                if (blockedCall && texts[0] === "block-inference") {
                    // Like a native call, this cannot process messages while blocked,
                    // including a stop request.
                    port.postMessage({ probe: "inference-entered" });
                    Atomics.wait(blockedCall, 0, 0);
                }
                return texts.map((text) =>
                    text === "pid"
                        ? new Float32Array([process.pid])
                        : text === "native-env"
                          ? new Float32Array([nativeEnv === "1" ? 1 : 0])
                          : text === "special-floats"
                            ? new Float32Array([-0, NaN, Infinity, -Infinity])
                            : new Float32Array([text.length, 0.125, -0.25]),
                );
            },
        },
        {
            // Otherwise one inference call per request, as the fixture always modelled it.
            batchSize: boundaryProbe ? 2 : Number.POSITIVE_INFINITY,
            exit: () => {
                if (workerData.holdExit) void exit.promise.then(() => process.exit(0));
                else process.exit(0);
            },
        },
    );
}
