import { expect, test } from "bun:test";
import { MockProvider } from "./server";

test("mock refuses a port already owned on its advertised IPv4 address", async () => {
    const foreign = Bun.serve({ hostname: "127.0.0.1", port: 0, fetch: () => new Response("foreign") });
    const mock = new MockProvider();
    try {
        await expect(mock.start({ port: foreign.port })).rejects.toThrow();
    } finally {
        await mock.stop();
        foreign.stop(true);
    }
});

test("advertised mock URL reaches the mock and unknown paths retain its 404 signature", async () => {
    const mock = new MockProvider();
    try {
        const { baseURL } = await mock.start();
        mock.setDefault({ text: "owned", usage: { input_tokens: 1, output_tokens: 1 } });
        const response = await fetch(`${baseURL}/messages`, { method: "POST", body: JSON.stringify({ model: "mock", messages: [], stream: false }) });
        expect(response.status).toBe(200);
        expect(await response.json()).toHaveProperty("content.0.text", "owned");
        expect(mock.requests()).toHaveLength(1);
        expect(mock.lastRequest()?.responseCompletedAt).toEqual(expect.any(Number));
        expect(mock.lastRequest()?.replyFinishedAt).toEqual(expect.any(Number));
        expect(mock.lastRequest()?.replyCancelledAt).toBeUndefined();
        const miss = await fetch(`${baseURL}/unknown`);
        expect(miss.status).toBe(404);
        expect(await miss.json()).toEqual({ error: "not_found", path: "/unknown" });
    } finally {
        await mock.stop();
    }
});

test("an Anthropic stream sends its start and keep-alive before the held answer", async () => {
    const mock = new MockProvider();
    const release = Promise.withResolvers<void>();
    try {
        const { baseURL } = await mock.start();
        mock.setDefault({
            text: "held answer",
            streamHoldUntil: release.promise,
            usage: { input_tokens: 1, output_tokens: 1 },
        });
        const response = await fetch(`${baseURL}/messages`, {
            method: "POST",
            body: JSON.stringify({ model: "mock", messages: [], stream: true }),
        });
        expect(response.status).toBe(200);
        const reader = response.body!.pipeThrough(new TextDecoderStream()).getReader();
        let opening = "";
        while (!opening.includes('"type":"ping"')) {
            const part = await reader.read();
            if (part.done) throw new Error("stream ended before its keep-alive");
            opening += part.value;
        }
        expect(opening).toStartWith("event: message_start\n");
        expect(opening).not.toContain("event: content_block_start");
        expect(opening).not.toContain("event: message_stop");
        const completedAt = mock.lastRequest()?.responseCompletedAt;
        expect(completedAt).toEqual(expect.any(Number));
        expect(mock.lastRequest()?.replyFinishedAt).toBeUndefined();
        expect(mock.lastRequest()?.replyCancelledAt).toBeUndefined();
        release.resolve();
        let answer = "";
        for (;;) {
            const part = await reader.read();
            if (part.done) break;
            answer += part.value;
        }
        expect(answer).toContain("held answer");
        expect(answer).toContain("event: message_stop");
        expect(mock.lastRequest()?.responseCompletedAt).toBe(completedAt);
        expect(mock.lastRequest()?.replyFinishedAt).toEqual(expect.any(Number));
        expect(mock.lastRequest()?.replyCancelledAt).toBeUndefined();
    } finally {
        release.resolve();
        await mock.stop();
    }
}, 10_000);

test("an Anthropic stream can disconnect while held and be released afterward", async () => {
    const mock = new MockProvider();
    const release = Promise.withResolvers<void>();
    try {
        const { baseURL } = await mock.start();
        mock.setDefault({
            text: "held answer",
            streamHoldUntil: release.promise,
            usage: { input_tokens: 1, output_tokens: 1 },
        });
        const client = new AbortController();
        const response = await fetch(`${baseURL}/messages`, {
            method: "POST",
            body: JSON.stringify({ model: "mock", messages: [], stream: true }),
            signal: client.signal,
        });
        const reader = response.body!.getReader();
        expect(new TextDecoder().decode((await reader.read()).value)).toStartWith(
            "event: message_start\n",
        );
        const completedAt = mock.lastRequest()?.responseCompletedAt;
        expect(completedAt).toEqual(expect.any(Number));
        expect(mock.lastRequest()?.replyFinishedAt).toBeUndefined();
        expect(mock.lastRequest()?.replyCancelledAt).toBeUndefined();
        client.abort();
        // Observe the server-side cancellation before releasing the hold so an
        // ordinary stream completion can't win the race with the disconnect.
        const deadline = Date.now() + 2_000;
        while (mock.lastRequest()?.replyCancelledAt === undefined && Date.now() < deadline) {
            await Bun.sleep(10);
        }
        expect(mock.lastRequest()?.replyCancelledAt).toEqual(expect.any(Number));
        await reader.cancel().catch(() => undefined);
        release.resolve();
        expect(mock.lastRequest()?.responseCompletedAt).toBe(completedAt);
        expect(mock.lastRequest()?.replyFinishedAt).toBeUndefined();
    } finally {
        release.resolve();
        await mock.stop();
    }
});
