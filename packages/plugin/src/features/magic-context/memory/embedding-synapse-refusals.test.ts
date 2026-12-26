import { expect, spyOn, test } from "bun:test";
import { createHash } from "node:crypto";
import catalog from "../testdata/synapse-models-list/both-tasks-marked.json";
import { SynapseEmbeddingProvider } from "./embedding-synapse";

type Item = { id: string; text: string };

function refusal(code: string, errorClass: string, retryAfterMs = 0) {
    return { result: { error: { code, class: errorClass, retry_after_ms: retryAfterMs } } };
}

function fixture(answer: (items: Item[]) => unknown) {
    const calls: Item[][] = [];
    const provider = new SynapseEmbeddingProvider({
        connectionFile: "fixture",
        projectRoot: "/repo",
        session: "refusals",
        queryTimeoutMs: 200,
        clientFactory: async () => ({
            async call<T>(_module: string, method: string, params: unknown) {
                if (method === "models.list") return catalog.response as T;
                const items =
                    method === "embed.query"
                        ? [params as Item]
                        : (params as { items: Item[] }).items;
                calls.push(items);
                const reply = answer(items);
                if (reply) return reply as T;
                return {
                    result: {
                        fingerprint:
                            "62b20d3a03d6e17a6022925dc3c5da4766bc89b1e11233d8c5c10d146871b37c",
                        table_epoch: 2,
                        vectors: items.map(({ id, text }) => {
                            const hash = createHash("sha256").update(text).digest("hex");
                            return {
                                id,
                                vector: [1, 2],
                                submitted_sha256: hash,
                                content_sha256: hash,
                            };
                        }),
                    },
                } as T;
            },
            close() {},
        }),
    });
    return { provider, calls };
}

test.each([
    "engine_crashed",
    "lane_paused",
    "shape_compiling",
    "future_transient",
])("retries the in-band %s reply and keeps the model usable", async (code) => {
    let refuse = true;
    const { provider, calls } = fixture(() => {
        if (!refuse) return;
        refuse = false;
        return refusal(code, "transient", 30);
    });
    const timer = spyOn(globalThis, "setTimeout");
    try {
        expect(await provider.embed("query")).toEqual(Float32Array.of(1, 2));
        expect(calls).toHaveLength(2);
        expect(timer).toHaveBeenCalledWith(expect.any(Function), 30);
        expect(provider.getLastFailureReason()).toBeNull();
    } finally {
        timer.mockRestore();
    }
});

test("enforces the reply class before using the meaning of its code", async () => {
    let first = true;
    const { provider, calls } = fixture(() => {
        if (!first) return;
        first = false;
        return refusal("model_not_installed", "transient");
    });
    expect(await provider.embed("query")).toEqual(Float32Array.of(1, 2));
    expect(calls).toHaveLength(2);
});

test("a retry hint beyond the query budget does not delay a later query or disable the model", async () => {
    const { provider, calls } = fixture(([item]) =>
        item.text === "first" ? refusal("lane_paused", "transient", 20_000) : undefined,
    );
    const timer = spyOn(globalThis, "setTimeout");
    try {
        expect(await provider.embed("first")).toBeNull();
        expect(timer).not.toHaveBeenCalledWith(expect.any(Function), 20_000);
    } finally {
        timer.mockRestore();
    }
    expect(provider.getLastFailureReason()).toMatchObject({ retryable: true });
    expect(await provider.embed("second")).toEqual(Float32Array.of(1, 2));
    expect(calls).toHaveLength(2);
});

test.each([
    "model_not_installed",
    "self_check_failed",
    "future_permanent",
])("does not retry or continue using a model after in-band %s", async (code) => {
    const { provider, calls } = fixture(() => refusal(code, "permanent"));
    expect(await provider.embed("first")).toBeNull();
    expect(provider.getLastFailureReason()).toMatchObject({ reason: code, retryable: false });
    expect(await provider.embed("second")).toBeNull();
    expect(calls).toHaveLength(1);
});

test("in-band not_certified continues to report a certification refusal", async () => {
    const { provider, calls } = fixture(() => refusal("not_certified", "permanent"));
    expect(await provider.embed("query")).toBeNull();
    expect(provider.getLastFailureReason()).toMatchObject({
        class: "certification_refusal",
        retryable: false,
    });
    expect(calls).toHaveLength(1);
});

test("in-band batch loading replays the batch instead of silently abandoning its texts", async () => {
    let first = true;
    const { provider, calls } = fixture(() => {
        if (!first) return;
        first = false;
        return refusal("model_loading", "transient");
    });
    expect(await provider.embedBatch(["a", "b"])).toEqual([
        Float32Array.of(1, 2),
        Float32Array.of(1, 2),
    ]);
    expect(calls).toHaveLength(2);
    expect(calls[0]).toEqual(calls[1]);
});

test("an over-limit query fails only that text", async () => {
    const { provider, calls } = fixture(([item]) =>
        item.text === "bad" ? refusal("sequence_too_long", "permanent") : undefined,
    );
    expect(await provider.embed("bad")).toBeNull();
    expect(provider.getLastFailureReason()).toMatchObject({ retryable: false });
    expect(await provider.embed("good")).toEqual(Float32Array.of(1, 2));
    expect(calls.map((items) => items[0].text)).toEqual(["bad", "good"]);
});

test("separates an over-limit text from a refused batch and embeds its neighbors", async () => {
    const { provider, calls } = fixture((items) =>
        items.some(({ text }) => text === "bad")
            ? refusal("sequence_too_long", "permanent")
            : undefined,
    );
    // One text more than the model takes in a request, so that a page follows the split one.
    const texts = ["a", "bad", "b", "c", "d", "e", "f", "g", "h"];
    expect(await provider.embedBatch(texts)).toEqual(
        texts.map((text) => (text === "bad" ? null : Float32Array.of(1, 2))),
    );
    expect(calls[0]).toHaveLength(8);
    expect(calls.at(-1)?.map((item) => item.text)).toEqual(["h"]);
    expect(await provider.embed("next query")).toEqual(Float32Array.of(1, 2));
});
