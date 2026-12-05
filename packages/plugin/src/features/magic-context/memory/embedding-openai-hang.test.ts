import { afterEach, beforeEach, describe, expect, jest, spyOn, test } from "bun:test";
import { createServer, type Server } from "node:http";
import type { Socket } from "node:net";
import { OpenAICompatibleEmbeddingProvider } from "./embedding-openai";
import { withQueryEmbeddingDeadline } from "./embedding-query-deadline";

describe("embedding endpoint that accepts but never responds", () => {
    let server: Server;
    const sockets = new Set<Socket>();
    let requests: number;
    let provider: OpenAICompatibleEmbeddingProvider;
    let responseStatus: number | undefined;
    let arrived: ReturnType<typeof Promise.withResolvers<void>>;

    beforeEach(async () => {
        requests = 0;
        responseStatus = undefined;
        arrived = Promise.withResolvers<void>();
        server = createServer((request, response) => {
            requests++;
            request.resume();
            if (responseStatus !== undefined) {
                response.writeHead(responseStatus);
                response.flushHeaders();
            }
            arrived.resolve();
        });
        server.on("connection", (socket) => {
            sockets.add(socket);
            socket.on("close", () => sockets.delete(socket));
        });
        await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
        const address = server.address();
        if (!address || typeof address === "string") throw new Error("missing server port");
        provider = new OpenAICompatibleEmbeddingProvider({
            endpoint: `http://127.0.0.1:${address.port}/v1`,
            model: "test-model",
            maxInputTokens: 8192,
        });
    });

    afterEach(async () => {
        for (const socket of sockets) socket.destroy();
        sockets.clear();
        await new Promise<void>((resolve) => server.close(() => resolve()));
        await provider.dispose();
    });

    test("three serial 30s hangs open the circuit and the fourth sends no request", async () => {
        jest.useFakeTimers({ doNotFake: ["setImmediate"] });
        const sent = spyOn(globalThis, "fetch");
        try {
            for (let i = 0; i < 3; i++) {
                arrived = Promise.withResolvers<void>();
                const embedding = provider.embed(`query ${i}`, undefined, "query");
                expect(await Promise.race([arrived.promise.then(() => "arrived"), embedding])).toBe(
                    "arrived",
                );
                const signal = sent.mock.calls[i]?.[1]?.signal;
                jest.advanceTimersByTime(29_999);
                expect(signal?.aborted).toBe(false);
                jest.advanceTimersByTime(1);
                expect(signal?.aborted).toBe(true);
                expect(await embedding).toBeNull();
                expect(requests).toBe(i + 1);
                expect(provider.getLastFailureReason()?.reason).toBe(
                    "request timed out after 30000ms",
                );
                expect(provider._getCircuitState()).toBe(i < 2 ? "closed" : "open");
            }
            let fourth: Float32Array | null | undefined;
            void provider.embed("fourth", undefined, "query").then((value) => {
                fourth = value;
            });
            // The open circuit refuses the fourth call before any request is sent. One
            // turn of the event loop is enough for that refusal to settle, however
            // slowly the loopback server delivers.
            await new Promise<void>((resolve) => setImmediate(resolve));
            expect(sent).toHaveBeenCalledTimes(3);
            expect(fourth).toBeNull();
            expect(requests).toBe(3);
        } finally {
            sent.mockRestore();
            jest.useRealTimers();
        }
    });

    test("refused connections still open the circuit", async () => {
        await new Promise<void>((resolve) => server.close(() => resolve()));
        for (let i = 0; i < 3; i++) expect(await provider.embed("query")).toBeNull();
        expect(provider._getCircuitState()).toBe("open");
        expect(requests).toBe(0);
    });

    for (const status of [200, 502, 429])
        test(`query deadline during a stalled HTTP ${status} body is counted at most once`, async () => {
            responseStatus = status;
            const reading = Promise.withResolvers<number>();
            const fetchReal = globalThis.fetch;
            const sent = spyOn(globalThis, "fetch").mockImplementation((async (input, init) => {
                const response = await fetchReal(input, init);
                const readBody = response.text.bind(response);
                response.text = () => {
                    reading.resolve(response.status);
                    return readBody();
                };
                return response;
            }) as typeof fetch);
            jest.useFakeTimers();
            try {
                let embedding: Promise<Float32Array | null> | undefined;
                const query = withQueryEmbeddingDeadline((signal) => {
                    embedding = provider.embed("query", signal, "query");
                    return embedding;
                });
                // Headers on the wire aren't enough: wait until the provider is
                // consuming the real body for the intended status.
                expect(await Promise.race([reading.promise, query])).toBe(status);
                const signal = sent.mock.calls[0]?.[1]?.signal;
                jest.advanceTimersByTime(4_999);
                expect(signal?.aborted).toBe(false);
                jest.advanceTimersByTime(1);
                expect(signal?.aborted).toBe(true);
                expect(await query).toBeNull();
                expect(await embedding).toBeNull();
                expect(provider._getFailureCount()).toBe(status === 429 ? 0 : 1);
                expect(provider._getCircuitState()).toBe("closed");
                expect(sent).toHaveBeenCalledTimes(1);
                expect(requests).toBe(1);
            } finally {
                sent.mockRestore();
                jest.useRealTimers();
            }
        });
});
