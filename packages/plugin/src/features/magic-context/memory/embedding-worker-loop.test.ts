import { describe, expect, test } from "bun:test";
import {
    EMBEDDING_WORKER_STOPPING_ERROR,
    type EmbeddingWorkerModel,
    serveEmbeddingWorker,
} from "./embedding-worker-loop";

/** A worker port and model whose every step the test controls. */
function fixture() {
    const posted: Record<string, unknown>[] = [];
    const events: string[] = [];
    let changed = Promise.withResolvers<void>();
    const record = (event: string) => {
        events.push(event);
        const previous = changed;
        changed = Promise.withResolvers<void>();
        previous.resolve();
    };
    let listener: ((message: unknown) => void) | undefined;
    const batches: { texts: string[]; finish: () => void }[] = [];
    const model: EmbeddingWorkerModel = {
        initialize: async () => true,
        getLastFailureReason: () => null,
        embedBatch: (texts) =>
            new Promise((resolve) => {
                record(`batch ${texts.join(",")}`);
                batches.push({
                    texts,
                    finish: () => resolve(texts.map((text) => new Float32Array([text.length]))),
                });
            }),
        dispose: async () => {
            record("dispose");
        },
    };
    serveEmbeddingWorker(
        {
            on: (_event, handler) => {
                listener = handler;
            },
            postMessage: (message) => {
                posted.push(message as Record<string, unknown>);
                const reply = message as { id?: number; control?: string; error?: string };
                record(
                    reply.control
                        ? `posted ${reply.control}`
                        : `reply ${reply.id}${reply.error ? ` ${reply.error}` : ""}`,
                );
            },
        },
        model,
        { batchSize: 2, exit: () => record("exit") },
    );
    const send = (message: unknown) => listener?.(message);
    let checked = 0;
    async function next(expected: string) {
        if (events.length === checked) await changed.promise;
        expect(events[checked++]).toBe(expected);
    }
    return { posted, events, batches, send, next };
}

describe("embedding worker loop", () => {
    test("cancelling a running request finishes its current batch but starts no others", async () => {
        const { batches, send, next, posted } = fixture();
        send({ id: 1, texts: ["a", "bb", "ccc", "dddd"] });
        await next("batch a,bb");

        // Queue the message to arrive at the batch boundary, not during the inference promise.
        setImmediate(() => send({ cancel: 1 }));
        batches[0]!.finish();
        await next("reply 1");
        expect(batches).toHaveLength(1);
        expect(posted).toEqual([{ id: 1, loaded: false }]);
    });

    test("cancels for unknown and finished ids do not affect later work", async () => {
        const { events, batches, send, next } = fixture();
        send({ cancel: 1 });
        send({ id: 1, texts: ["a"] });
        await next("batch a");
        batches[0]!.finish();
        await next("reply 1");

        send({ cancel: 1 });
        send({ id: 1, texts: ["bb"] });
        await next("batch bb");
        batches[1]!.finish();
        await next("reply 1");
        expect(events).toEqual(["batch a", "reply 1", "batch bb", "reply 1"]);
    });

    test("a stop lets the running inference finish, starts nothing after it, then releases the model and exits", async () => {
        const { events, batches, send, next, posted } = fixture();
        send({ id: 1, texts: ["a", "bb", "ccc", "dddd"] });
        await next("batch a,bb");

        send({ stop: true });
        send({ id: 2, texts: ["late"] });
        await next("posted stopping");
        await next(`reply 2 ${EMBEDDING_WORKER_STOPPING_ERROR}`);
        // The running batch has not been interrupted, so nothing is released yet.
        expect(events).toEqual([
            "batch a,bb",
            "posted stopping",
            `reply 2 ${EMBEDDING_WORKER_STOPPING_ERROR}`,
        ]);
        expect(posted[0]).toMatchObject({ control: "stopping", busy: true });

        batches[0]!.finish();
        await next(`reply 1 Error: ${EMBEDDING_WORKER_STOPPING_ERROR}`);
        await next("dispose");
        await next("posted stopped");
        await next("exit");
        // The second batch of request 1 never starts; neither does request 2.
        expect(batches).toHaveLength(1);
        expect(events).toEqual([
            "batch a,bb",
            "posted stopping",
            `reply 2 ${EMBEDDING_WORKER_STOPPING_ERROR}`,
            `reply 1 Error: ${EMBEDDING_WORKER_STOPPING_ERROR}`,
            "dispose",
            "posted stopped",
            "exit",
        ]);
    });

    test("a request queued behind the running one never starts after a stop", async () => {
        const { events, batches, send, next } = fixture();
        send({ id: 1, texts: ["a"] });
        send({ id: 2, texts: ["b"] });
        await next("batch a");
        send({ stop: true });
        batches[0]!.finish();
        await next("posted stopping");
        await next("reply 1");
        await next(`reply 2 ${EMBEDDING_WORKER_STOPPING_ERROR}`);
        await next("dispose");
        await next("posted stopped");
        await next("exit");
        expect(batches).toHaveLength(1);
        expect(events).toEqual([
            "batch a",
            "posted stopping",
            "reply 1",
            `reply 2 ${EMBEDDING_WORKER_STOPPING_ERROR}`,
            "dispose",
            "posted stopped",
            "exit",
        ]);
    });

    test("a repeated stop request is ignored", async () => {
        const { events, batches, send, next } = fixture();
        send({ id: 1, texts: ["a"] });
        await next("batch a");
        send({ stop: true });
        send({ stop: true });
        batches[0]!.finish();
        await next("posted stopping");
        await next("reply 1");
        await next("dispose");
        await next("posted stopped");
        await next("exit");
        expect(events.filter((event) => event === "posted stopping")).toHaveLength(1);
        expect(events.filter((event) => event === "exit")).toHaveLength(1);
    });

    test("an idle worker stops without waiting", async () => {
        const { events, send, next, posted } = fixture();
        send({ stop: true });
        await next("posted stopping");
        await next("dispose");
        await next("posted stopped");
        await next("exit");
        expect(posted[0]).toEqual({ control: "stopping", busy: false, busyMs: 0 });
        expect(events).toEqual(["posted stopping", "dispose", "posted stopped", "exit"]);
    });

    test("requests between batches still return every vector when no stop arrives", async () => {
        const { batches, send, next, posted } = fixture();
        send({ id: 1, texts: ["a", "bb", "ccc"] });
        await next("batch a,bb");
        batches[0]!.finish();
        await next("batch ccc");
        batches[1]!.finish();
        await next("reply 1");
        expect(batches.map((batch) => batch.texts)).toEqual([["a", "bb"], ["ccc"]]);
        const reply = posted[0] as { id: number; vectors: Float32Array[] };
        expect(reply.id).toBe(1);
        expect(reply.vectors.map((vector) => vector[0])).toEqual([1, 2, 3]);
    });
});
