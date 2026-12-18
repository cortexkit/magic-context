import { afterEach, beforeEach, describe, expect, jest, spyOn, test } from "bun:test";
import type { EmbeddingConfig } from "../../../config/schema/magic-context";
import { estimateTokens } from "../../../hooks/magic-context/read-session-formatting";
import { CHUNK_WINDOW_SAFETY_RATIO } from "../compartment-chunk-embedding";
import { getEmbeddingProviderIdentity } from "./embedding-identity";
import { QWEN3_QUERY_INSTRUCTION, resolveEmbeddingTextPrefixes } from "./embedding-model-match";
import { embeddingModelsMatch, OpenAICompatibleEmbeddingProvider } from "./embedding-openai";

describe("provider modelId matches canonical identity (write/read must agree)", () => {
    // The provider's own this.modelId is what WRITES are stored under; the
    // registry/GC/reads resolve via getEmbeddingProviderIdentity(config). Any
    // identity-affecting field present in one but not the other splits the
    // vector space → silent zero-results + GC of valid vectors. Lock parity
    // across every identity-affecting field.
    const cases: Array<{ name: string; config: EmbeddingConfig }> = [
        {
            name: "endpoint+model only",
            config: { provider: "openai-compatible", endpoint: "http://h/v1", model: "m" },
        },
        {
            name: "with api_key + input_type",
            config: {
                provider: "openai-compatible",
                endpoint: "http://h/v1",
                model: "m",
                api_key: "k",
                input_type: "passage",
            },
        },
        {
            name: "with truncate set",
            config: {
                provider: "openai-compatible",
                endpoint: "http://h/v1",
                model: "m",
                truncate: "END",
            },
        },
        {
            name: "with dimensions set (width picks a subspace)",
            config: {
                provider: "openai-compatible",
                endpoint: "http://h/v1",
                model: "qwen/qwen3-embedding-8b",
                dimensions: 768,
            },
        },
        {
            name: "with dimensions + input_type + truncate together",
            config: {
                provider: "openai-compatible",
                endpoint: "http://h/v1",
                model: "qwen/qwen3-embedding-8b",
                api_key: "k",
                input_type: "passage",
                truncate: "END",
                dimensions: 1024,
            },
        },
        {
            name: "with document prefix",
            config: {
                provider: "openai-compatible",
                endpoint: "http://h/v1",
                model: "nomic-ai/nomic-embed-text-v1.5",
                document_prefix: "custom-document: ",
            },
        },
    ];
    for (const c of cases) {
        test(c.name, () => {
            const provider = new OpenAICompatibleEmbeddingProvider({
                endpoint: c.config.endpoint,
                model: c.config.model,
                apiKey: c.config.provider === "openai-compatible" ? c.config.api_key : undefined,
                inputType:
                    c.config.provider === "openai-compatible" ? c.config.input_type : undefined,
                queryInstruction:
                    c.config.provider === "openai-compatible"
                        ? c.config.query_instruction
                        : undefined,
                documentPrefix:
                    c.config.provider === "openai-compatible"
                        ? c.config.document_prefix
                        : undefined,
                truncate: c.config.provider === "openai-compatible" ? c.config.truncate : undefined,
                dimensions:
                    c.config.provider === "openai-compatible" ? c.config.dimensions : undefined,
            });
            expect(provider.modelId).toBe(getEmbeddingProviderIdentity(c.config));
        });
    }
});

describe("embeddingModelsMatch token-boundary semantics", () => {
    test("exact match", () => {
        expect(embeddingModelsMatch("qwen3-embedding-4b", "qwen3-embedding-4b")).toBe(true);
    });
    test("version-expansion suffix on a boundary matches", () => {
        expect(embeddingModelsMatch("text-embedding-3-small-v1", "text-embedding-3-small")).toBe(
            true,
        );
    });
    test("vendor-prefix trim on a boundary matches (either direction)", () => {
        expect(
            embeddingModelsMatch("openai/text-embedding-3-small", "text-embedding-3-small"),
        ).toBe(true);
        expect(
            embeddingModelsMatch("text-embedding-3-small", "openai/text-embedding-3-small"),
        ).toBe(true);
    });
    test("matches OpenRouter's canonicalized prefix and variant removal (#306)", () => {
        expect(
            embeddingModelsMatch(
                "private/openrouter/nvidia/llama-nemotron-embed-vl-1b-v2",
                "nvidia/llama-nemotron-embed-vl-1b-v2:free",
            ),
        ).toBe(true);
    });
    test("matches a single-sided variant tag", () => {
        expect(embeddingModelsMatch("X:latest", "X")).toBe(true);
    });
    test("matches equal tags", () => {
        expect(embeddingModelsMatch("X:free", "X:free")).toBe(true);
    });
    test("rejects different model-size tags", () => {
        expect(embeddingModelsMatch("mxbai-embed-large:335m", "mxbai-embed-large:137m")).toBe(
            false,
        );
        expect(embeddingModelsMatch("nomic-embed-text:v1", "nomic-embed-text:v1.5")).toBe(false);
    });
    test("still rejects a genuine substitution with a variant tag", () => {
        expect(
            embeddingModelsMatch("all-minilm-l6-v2", "nvidia/llama-nemotron-embed-vl-1b-v2:free"),
        ).toBe(false);
    });
    test("REJECTS a broad configured name contained as an interior token (corruption hole)", () => {
        // The bug: served `…-qwen3-embedding-0.6b` contains configured `qwen3-embedding`
        // but `0.6b` is a distinct model token, not a version suffix.
        expect(embeddingModelsMatch("text-embedding-qwen3-embedding-0.6b", "qwen3-embedding")).toBe(
            false,
        );
        expect(
            embeddingModelsMatch("qwen3-embedding-4b-dwq", "text-embedding-qwen3-embedding-0.6b"),
        ).toBe(false);
    });
    test("REJECTS a non-boundary prefix collision (small vs smaller)", () => {
        expect(embeddingModelsMatch("text-embedding-3-smallish", "text-embedding-3-small")).toBe(
            false,
        );
    });
    test("empty served or requested cannot be compared → not rejected", () => {
        expect(embeddingModelsMatch("", "anything")).toBe(true);
        expect(embeddingModelsMatch("anything", "")).toBe(true);
    });
});

type FetchLike = typeof fetch;

function makeProvider(): OpenAICompatibleEmbeddingProvider {
    return new OpenAICompatibleEmbeddingProvider({
        endpoint: "http://127.0.0.1:65535",
        model: "test-model",
    });
}

function successResponse(count = 1): Response {
    const body = {
        data: Array.from({ length: count }, () => ({ embedding: [0.1, 0.2, 0.3] })),
    };
    return new Response(JSON.stringify(body), {
        status: 200,
        headers: { "content-type": "application/json" },
    });
}

function errorResponse(): Response {
    return new Response("internal", { status: 500 });
}

describe("OpenAICompatibleEmbeddingProvider request body (NVIDIA NIM fields, issue #127)", () => {
    let fetchSpy: ReturnType<typeof spyOn<typeof globalThis, "fetch">>;

    beforeEach(() => {
        fetchSpy = spyOn(globalThis, "fetch");
    });
    afterEach(() => {
        fetchSpy.mockRestore();
    });

    async function capturedBody(
        provider: OpenAICompatibleEmbeddingProvider,
    ): Promise<Record<string, unknown>> {
        fetchSpy.mockImplementation((async () => successResponse()) as FetchLike);
        await provider.embed("hello");
        const init = fetchSpy.mock.calls[0]?.[1] as RequestInit;
        return JSON.parse(init.body as string) as Record<string, unknown>;
    }

    test("includes input_type and truncate when configured", async () => {
        const provider = new OpenAICompatibleEmbeddingProvider({
            endpoint: "http://127.0.0.1:65535",
            model: "nvidia/nv-embed",
            inputType: "passage",
            truncate: "END",
        });
        const body = await capturedBody(provider);
        expect(body.input_type).toBe("passage");
        expect(body.truncate).toBe("END");
        expect(body.model).toBe("nvidia/nv-embed");
    });

    test("omits input_type and truncate entirely when unset (standard OpenAI unaffected)", async () => {
        const provider = new OpenAICompatibleEmbeddingProvider({
            endpoint: "http://127.0.0.1:65535",
            model: "text-embedding-3-small",
        });
        const body = await capturedBody(provider);
        expect("input_type" in body).toBe(false);
        expect("truncate" in body).toBe(false);
        expect(body.input).toBeDefined();
    });

    test("sends dimensions when configured (Matryoshka output width)", async () => {
        const provider = new OpenAICompatibleEmbeddingProvider({
            endpoint: "http://127.0.0.1:65535",
            model: "qwen/qwen3-embedding-8b",
            dimensions: 768,
        });
        const body = await capturedBody(provider);
        expect(body.dimensions).toBe(768);
    });

    test("omits dimensions entirely when unset (endpoint default instead)", async () => {
        const provider = new OpenAICompatibleEmbeddingProvider({
            endpoint: "http://127.0.0.1:65535",
            model: "qwen/qwen3-embedding-8b",
        });
        const body = await capturedBody(provider);
        expect("dimensions" in body).toBe(false);
    });

    test("ignores a non-integer / non-positive dimensions value instead of sending it", async () => {
        for (const bad of [0, -768, 1.5, Number.NaN]) {
            fetchSpy.mockClear();
            const provider = new OpenAICompatibleEmbeddingProvider({
                endpoint: "http://127.0.0.1:65535",
                model: "qwen/qwen3-embedding-8b",
                dimensions: bad,
            });
            expect("dimensions" in (await capturedBody(provider))).toBe(false);
        }
    });

    test("coerces empty / whitespace-only input to a space so the provider can't 400 the batch", async () => {
        const provider = new OpenAICompatibleEmbeddingProvider({
            endpoint: "http://127.0.0.1:65535",
            model: "text-embedding-3-small",
        });
        fetchSpy.mockImplementation((async () => successResponse()) as FetchLike);
        await provider.embedBatch(["", "   ", "real text", "\n\t"]);
        const init = fetchSpy.mock.calls[0]?.[1] as RequestInit;
        const body = JSON.parse(init.body as string) as { input: string[] };
        // Empty / whitespace inputs become a single space; real text is untouched.
        expect(body.input).toEqual([" ", " ", "real text", " "]);
    });

    test("caps long query inputs including the instruction prefix", async () => {
        const provider = new OpenAICompatibleEmbeddingProvider({
            endpoint: "http://127.0.0.1:65535",
            model: "test-model",
            queryInstruction: "Q: ",
            maxInputTokens: 8,
        });
        fetchSpy.mockImplementation((async () => successResponse()) as FetchLike);
        await provider.embed("a".repeat(200), undefined, "query");
        const init = fetchSpy.mock.calls[0]?.[1] as RequestInit;
        const body = JSON.parse(init.body as string) as { input: string[] };
        expect(body.input[0]?.startsWith("Q: ")).toBe(true);
        expect(body.input[0]?.length).toBeLessThan(203);
    });

    test("keeps inputs under the cap byte for byte", async () => {
        const provider = new OpenAICompatibleEmbeddingProvider({
            endpoint: "http://127.0.0.1:65535",
            model: "test-model",
            maxInputTokens: 20,
        });
        fetchSpy.mockImplementation((async () => successResponse()) as FetchLike);
        await provider.embedBatch(["short text"]);
        const init = fetchSpy.mock.calls[0]?.[1] as RequestInit;
        const body = JSON.parse(init.body as string) as { input: string[] };
        expect(body.input[0]).toBe("short text");
    });

    test("sends a full-size chunk whole but caps the same text as a query", async () => {
        // A chunk sized to the chunker's margin, plus a document prefix, sits between
        // that margin and the full limit: documents must go out whole, queries capped.
        const maxInputTokens = 100;
        let text = "";
        while (estimateTokens(`D: ${text}w `) <= maxInputTokens) text += "w ";
        expect(estimateTokens(`D: ${text}`)).toBeGreaterThan(
            Math.floor(maxInputTokens * CHUNK_WINDOW_SAFETY_RATIO),
        );
        const provider = new OpenAICompatibleEmbeddingProvider({
            endpoint: "http://127.0.0.1:65535",
            model: "test-model",
            documentPrefix: "D: ",
            queryInstruction: "D: ",
            maxInputTokens,
        });
        fetchSpy.mockImplementation((async () => successResponse()) as FetchLike);
        await provider.embedBatch([text], undefined, "passage");
        await provider.embed(text, undefined, "query");
        const sent = fetchSpy.mock.calls.map(
            (call) =>
                (JSON.parse((call[1] as RequestInit).body as string) as { input: string[] })
                    .input[0],
        );
        expect(sent[0]).toBe(`D: ${text}`);
        expect(sent[1]?.length).toBeLessThan(`D: ${text}`.length);
    });

    test("does not split a surrogate pair at the cap boundary", async () => {
        const provider = new OpenAICompatibleEmbeddingProvider({
            endpoint: "http://127.0.0.1:65535",
            model: "test-model",
            maxInputTokens: 2,
        });
        fetchSpy.mockImplementation((async () => successResponse()) as FetchLike);
        await provider.embedBatch(["ab😀z"]);
        const init = fetchSpy.mock.calls[0]?.[1] as RequestInit;
        const body = JSON.parse(init.body as string) as { input: string[] };
        expect(body.input[0]).toBe("ab");
    });

    test("purpose query sends queryInputType when configured (#155)", async () => {
        const provider = new OpenAICompatibleEmbeddingProvider({
            endpoint: "http://127.0.0.1:65535",
            model: "nvidia/nv-embed",
            inputType: "passage",
            queryInputType: "query",
        });
        fetchSpy.mockImplementation((async () => successResponse()) as FetchLike);
        await provider.embed("search text", undefined, "query");
        const init = fetchSpy.mock.calls[0]?.[1] as RequestInit;
        const body = JSON.parse(init.body as string) as Record<string, unknown>;
        expect(body.input_type).toBe("query");
    });

    test("purpose passage sends inputType when configured (#155)", async () => {
        const provider = new OpenAICompatibleEmbeddingProvider({
            endpoint: "http://127.0.0.1:65535",
            model: "nvidia/nv-embed",
            inputType: "passage",
            queryInputType: "query",
        });
        fetchSpy.mockImplementation((async () => successResponse()) as FetchLike);
        await provider.embed("stored text", undefined, "passage");
        const init = fetchSpy.mock.calls[0]?.[1] as RequestInit;
        const body = JSON.parse(init.body as string) as Record<string, unknown>;
        expect(body.input_type).toBe("passage");
    });

    test("purpose query falls back to inputType when queryInputType unset (backward compat)", async () => {
        const provider = new OpenAICompatibleEmbeddingProvider({
            endpoint: "http://127.0.0.1:65535",
            model: "nvidia/nv-embed",
            inputType: "passage",
        });
        fetchSpy.mockImplementation((async () => successResponse()) as FetchLike);
        await provider.embed("search text", undefined, "query");
        const init = fetchSpy.mock.calls[0]?.[1] as RequestInit;
        const body = JSON.parse(init.body as string) as Record<string, unknown>;
        expect(body.input_type).toBe("passage");
    });

    test("purpose query with both input types unset omits input_type", async () => {
        const provider = new OpenAICompatibleEmbeddingProvider({
            endpoint: "http://127.0.0.1:65535",
            model: "text-embedding-3-small",
        });
        fetchSpy.mockImplementation((async () => successResponse()) as FetchLike);
        await provider.embed("search text", undefined, "query");
        const init = fetchSpy.mock.calls[0]?.[1] as RequestInit;
        const body = JSON.parse(init.body as string) as Record<string, unknown>;
        expect("input_type" in body).toBe(false);
    });
});

describe("embedding model-family text recipes", () => {
    test("normalizes vendor prefixes and OpenRouter tags for instruct families", () => {
        expect(
            resolveEmbeddingTextPrefixes("private/openrouter/qwen/qwen3-embedding-8b:free"),
        ).toEqual({ queryPrefix: QWEN3_QUERY_INSTRUCTION, documentPrefix: "" });
        expect(resolveEmbeddingTextPrefixes("Alibaba-NLP/gte-Qwen2-7B-instruct:latest")).toEqual({
            queryPrefix: QWEN3_QUERY_INSTRUCTION,
            documentPrefix: "",
        });
        expect(resolveEmbeddingTextPrefixes("intfloat/multilingual-e5-large-instruct")).toEqual({
            queryPrefix: QWEN3_QUERY_INSTRUCTION,
            documentPrefix: "",
        });
    });

    test("keeps plain encoders bare and gives Nomic its asymmetric recipe", () => {
        expect(resolveEmbeddingTextPrefixes("openai/text-embedding-3-small")).toEqual({
            queryPrefix: "",
            documentPrefix: "",
        });
        expect(resolveEmbeddingTextPrefixes("nomic-ai/nomic-embed-text-v1.5:latest")).toEqual({
            queryPrefix: "search_query: ",
            documentPrefix: "search_document: ",
        });
    });
});

describe("OpenAICompatibleEmbeddingProvider instruction wire", () => {
    test("sends the exact family recipe by purpose and honors the disable override", async () => {
        const inputs: string[][] = [];
        const server = Bun.serve({
            hostname: "127.0.0.1",
            port: 0,
            async fetch(request) {
                const body = (await request.json()) as { input: string[]; model: string };
                inputs.push(body.input);
                return Response.json({
                    model: body.model,
                    data: body.input.map(() => ({ embedding: [0.1, 0.2, 0.3] })),
                });
            },
        });
        const endpoint = `http://127.0.0.1:${server.port}/v1`;

        try {
            const qwen = new OpenAICompatibleEmbeddingProvider({
                endpoint,
                model: "qwen/qwen3-embedding-8b:free",
            });
            await qwen.embed("find the answer", undefined, "query");
            await qwen.embed("stored passage", undefined, "passage");

            const disabled = new OpenAICompatibleEmbeddingProvider({
                endpoint,
                model: "qwen/qwen3-embedding-8b:free",
                queryInstruction: false,
            });
            await disabled.embed("find the answer", undefined, "query");
            await disabled.embed("stored passage", undefined, "passage");

            const plain = new OpenAICompatibleEmbeddingProvider({
                endpoint,
                model: "text-embedding-3-small",
            });
            await plain.embed("plain query", undefined, "query");
            await plain.embed("plain document", undefined, "passage");

            const nomic = new OpenAICompatibleEmbeddingProvider({
                endpoint,
                model: "nomic-ai/nomic-embed-text-v1.5",
            });
            await nomic.embed("nomic query", undefined, "query");
            await nomic.embed("nomic document", undefined, "passage");
        } finally {
            server.stop(true);
        }

        expect(inputs).toEqual([
            [`${QWEN3_QUERY_INSTRUCTION}find the answer`],
            ["stored passage"],
            ["find the answer"],
            ["stored passage"],
            ["plain query"],
            ["plain document"],
            ["search_query: nomic query"],
            ["search_document: nomic document"],
        ]);
    });
});

describe("OpenAICompatibleEmbeddingProvider circuit breaker", () => {
    let fetchSpy: ReturnType<typeof spyOn<typeof globalThis, "fetch">>;

    beforeEach(() => {
        fetchSpy = spyOn(globalThis, "fetch");
    });

    afterEach(() => {
        fetchSpy.mockRestore();
    });

    test("opens circuit after 3 consecutive failures within window", async () => {
        fetchSpy.mockImplementation((async () => errorResponse()) as FetchLike);

        const provider = makeProvider();
        await provider.embed("one");
        await provider.embed("two");
        expect(provider._getCircuitState()).toBe("closed");
        expect(provider._getFailureCount()).toBe(2);

        await provider.embed("three");
        expect(provider._getCircuitState()).toBe("open");
    });

    test.each([
        ["HTTP error", () => new Response("bad gateway", { status: 502 })],
        ["empty body", () => new Response("")],
        ["malformed JSON", () => new Response("{")],
        ["model substitution", () => Response.json({ model: "other", data: [] })],
        ["missing data", () => Response.json({})],
        ["empty data", () => Response.json({ data: [] })],
        ["invalid slots", () => Response.json({ data: [{ index: 7, embedding: [1] }] })],
        ["missing vectors", () => Response.json({ data: [{}] })],
        [
            "transport error",
            () => {
                throw new Error("connection reset");
            },
        ],
    ] as const)("timestamps delayed %s failures at request start", async (_name, response) => {
        let now = 0;
        const clock = spyOn(Date, "now").mockImplementation(() => now);
        fetchSpy.mockImplementation(async () => {
            now += 30_000;
            return response();
        });
        try {
            const provider = makeProvider();
            for (let i = 0; i < 3; i++) {
                expect(await provider.embed("query")).toBeNull();
                if (i < 2) {
                    expect(
                        (provider as unknown as { failureTimes: number[] }).failureTimes,
                    ).toEqual([0, 30_010].slice(0, i + 1));
                }
                now += 10;
            }
            expect(provider._getCircuitState()).toBe("open");
        } finally {
            clock.mockRestore();
        }
    });

    test("failure window includes its boundary and expires older starts", async () => {
        let now = 0;
        const clock = spyOn(Date, "now").mockImplementation(() => now);
        fetchSpy.mockImplementation(async () => errorResponse());
        try {
            const provider = makeProvider();
            await provider.embed("start");
            now = 45_000;
            await provider.embed("middle");
            now = 90_000;
            await provider.embed("boundary");
            expect(provider._getCircuitState()).toBe("open");

            provider._resetCircuit();
            now = 0;
            await provider.embed("start");
            now = 45_000;
            await provider.embed("middle");
            now = 90_001;
            await provider.embed("outside");
            expect(provider._getCircuitState()).toBe("closed");
            expect(provider._getFailureCount()).toBe(2);
        } finally {
            clock.mockRestore();
        }
    });

    test("open circuit short-circuits without issuing fetch", async () => {
        fetchSpy.mockImplementation((async () => errorResponse()) as FetchLike);

        const provider = makeProvider();
        await provider.embed("a");
        await provider.embed("b");
        await provider.embed("c");
        expect(provider._getCircuitState()).toBe("open");

        const beforeCount = fetchSpy.mock.calls.length;
        const result = await provider.embed("d");
        expect(result).toBeNull();
        expect(fetchSpy.mock.calls.length).toBe(beforeCount); // no new fetch
    });

    test("success resets failure counters", async () => {
        let fail = true;
        fetchSpy.mockImplementation((async () =>
            fail ? errorResponse() : successResponse()) as FetchLike);

        const provider = makeProvider();
        await provider.embed("x");
        await provider.embed("y");
        expect(provider._getFailureCount()).toBe(2);

        fail = false;
        const result = await provider.embed("ok");
        expect(result).not.toBeNull();
        expect(provider._getFailureCount()).toBe(0);
        expect(provider._getCircuitState()).toBe("closed");
    });

    test("aborts fetch when it exceeds timeout (AbortError path records failure)", async () => {
        // Simulate a fetch that throws AbortError (our AbortController fired).
        fetchSpy.mockImplementation(async () => {
            const err = new Error("The operation was aborted");
            err.name = "AbortError";
            throw err;
        });

        const provider = makeProvider();
        const result = await provider.embed("will time out");
        expect(result).toBeNull();
        expect(provider._getFailureCount()).toBe(1);
    });

    test("failures outside the rolling window don't accumulate toward open", async () => {
        fetchSpy.mockImplementation((async () => errorResponse()) as FetchLike);

        const provider = makeProvider();

        // Trigger a failure, then age the internal failureTimes out of window
        // by resetting the circuit (which also clears the window).
        await provider.embed("one");
        expect(provider._getFailureCount()).toBe(1);
        provider._resetCircuit();

        await provider.embed("two");
        await provider.embed("three");
        expect(provider._getFailureCount()).toBe(2);
        expect(provider._getCircuitState()).toBe("closed");
    });

    test("half-open probe: single failure re-opens circuit (canonical pattern)", async () => {
        fetchSpy.mockImplementation((async () => errorResponse()) as FetchLike);

        const provider = makeProvider();
        // Drive to OPEN.
        await provider.embed("a");
        await provider.embed("b");
        await provider.embed("c");
        expect(provider._getCircuitState()).toBe("open");

        // Simulate open-timer elapsed by mutating circuit state directly
        // via the test hook. We don't want to wait 5 minutes in a test.
        provider._resetCircuit();
        // Manually drive state to "open timer elapsed, next call is a probe"
        // — simplest path: force OPEN with a past timestamp.
        (provider as unknown as { circuitOpenUntil: number }).circuitOpenUntil = Date.now() - 10;

        // First call after timer elapse = half-open probe. Still failing →
        // SINGLE failure re-opens. Not 3 like CLOSED state.
        const beforeProbeFailureCount = provider._getFailureCount();
        await provider.embed("probe");
        expect(provider._getFailureCount()).toBe(beforeProbeFailureCount); // window cleared on re-open
        expect(provider._getCircuitState()).toBe("open");
    });

    test("half-open probe in flight: concurrent callers short-circuit (no stampede)", async () => {
        // Hang forever to keep the probe in flight.
        let hangResolver: ((r: Response) => void) | undefined;
        fetchSpy.mockImplementation(
            (async () =>
                new Promise<Response>((resolve) => {
                    hangResolver = resolve;
                })) as FetchLike,
        );

        const provider = makeProvider();
        // Force OPEN with elapsed timer.
        (provider as unknown as { circuitOpenUntil: number }).circuitOpenUntil = Date.now() - 10;

        // Caller 1 claims the probe slot. Doesn't await yet.
        const probePromise = provider.embed("probe-caller");

        // Give the promise a microtask tick to claim the probe slot.
        await Promise.resolve();

        // Now caller 2 should short-circuit — probe is in flight, only
        // one caller at a time during half-open.
        const beforeConcurrentFetches = fetchSpy.mock.calls.length;
        const concurrentResult = await provider.embed("concurrent-caller");
        expect(concurrentResult).toBeNull();
        // No new fetch was issued by caller 2.
        expect(fetchSpy.mock.calls.length).toBe(beforeConcurrentFetches);

        // Let the probe finish (success → circuit closes).
        hangResolver?.(successResponse());
        await probePromise;
        expect(provider._getCircuitState()).toBe("closed");
    });

    test("outer caller abort doesn't count against the circuit", async () => {
        const requested = Promise.withResolvers<void>();
        // Fetch that respects the incoming signal and throws AbortError on abort.
        fetchSpy.mockImplementation((async (_url, init) => {
            const signal = (init as RequestInit | undefined)?.signal;
            if (signal) {
                return new Promise<Response>((_resolve, reject) => {
                    signal.addEventListener("abort", () => {
                        const err = new Error("The operation was aborted");
                        err.name = "AbortError";
                        reject(err);
                    });
                    requested.resolve();
                });
            }
            requested.reject(new Error("fetch did not receive an abort signal"));
            return successResponse();
        }) as FetchLike);

        const provider = makeProvider();
        const outerController = new AbortController();
        const outerSignal = outerController.signal;

        jest.useFakeTimers({ doNotFake: ["setImmediate"] });
        try {
            const pending = provider.embed("hang but outer aborts", outerSignal);
            await Promise.race([requested.promise, pending]);
            expect(fetchSpy).toHaveBeenCalledTimes(1);
            outerController.abort();
            expect(await pending).toBeNull();
            // An endpoint can be healthy even when its caller stops waiting.
            expect(provider._getFailureCount()).toBe(0);
        } finally {
            outerController.abort();
            jest.useRealTimers();
        }
    });

    test("treats 200 with empty body as a typed failure (no SyntaxError leak)", async () => {
        // Real-world LMStudio / Cerebras / Fireworks behavior under load: a
        // 200 OK with an empty body. Pre-fix, this surfaced as a confusing
        // `Unexpected end of JSON input` SyntaxError from response.json().
        fetchSpy.mockImplementation(
            (async () =>
                new Response("", {
                    status: 200,
                    headers: { "content-type": "application/json" },
                })) as FetchLike,
        );

        const provider = makeProvider();
        const result = await provider.embed("text");
        expect(result).toBeNull();
        // It still counts as a failure for circuit purposes — endpoint is up
        // but not actually embedding, which is the same operational signal.
        expect(provider._getFailureCount()).toBe(1);
    });

    test("treats 200 with non-JSON body as a typed failure (no SyntaxError leak)", async () => {
        // Some upstream proxies can return an HTML error page with a 200
        // status. Don't let JSON.parse errors poison the log.
        fetchSpy.mockImplementation(
            (async () =>
                new Response("<html>upstream error</html>", {
                    status: 200,
                    headers: { "content-type": "text/html" },
                })) as FetchLike,
        );

        const provider = makeProvider();
        const result = await provider.embed("text");
        expect(result).toBeNull();
        expect(provider._getFailureCount()).toBe(1);
    });
});

describe("OpenAICompatibleEmbeddingProvider model-substitution guard", () => {
    let fetchSpy: ReturnType<typeof spyOn<typeof globalThis, "fetch">>;
    beforeEach(() => {
        fetchSpy = spyOn(globalThis, "fetch");
    });
    afterEach(() => {
        fetchSpy.mockRestore();
    });

    function modelResponse(model: string): Response {
        return new Response(JSON.stringify({ model, data: [{ embedding: [0.1, 0.2, 0.3] }] }), {
            status: 200,
            headers: { "content-type": "application/json" },
        });
    }

    test("rejects vectors when the endpoint serves a DIFFERENT model (LMStudio substitution)", async () => {
        fetchSpy.mockImplementation((async () =>
            // requested qwen3-embedding-4b-dwq but LMStudio serves the loaded 0.6b
            modelResponse("text-embedding-qwen3-embedding-0.6b")) as FetchLike);
        const provider = new OpenAICompatibleEmbeddingProvider({
            endpoint: "http://127.0.0.1:65535",
            model: "qwen3-embedding-4b-dwq",
        });
        const result = await provider.embed("text");
        expect(result).toBeNull();
        // Treated as a failure so the circuit breaker backs off the misrouting endpoint.
        expect(provider._getFailureCount()).toBe(1);
    });

    test("accepts vectors when the served model matches exactly", async () => {
        fetchSpy.mockImplementation((async () =>
            modelResponse("qwen3-embedding-4b-dwq")) as FetchLike);
        const provider = new OpenAICompatibleEmbeddingProvider({
            endpoint: "http://127.0.0.1:65535",
            model: "qwen3-embedding-4b-dwq",
        });
        const result = await provider.embed("text");
        expect(result).not.toBeNull();
        expect(provider._getFailureCount()).toBe(0);
    });

    test("tolerates version-expanded / prefix model names (no false rejection)", async () => {
        fetchSpy.mockImplementation((async () =>
            modelResponse("text-embedding-3-small-v1")) as FetchLike);
        const provider = new OpenAICompatibleEmbeddingProvider({
            endpoint: "http://127.0.0.1:65535",
            model: "text-embedding-3-small",
        });
        const result = await provider.embed("text");
        expect(result).not.toBeNull();
        expect(provider._getFailureCount()).toBe(0);
    });

    test("accepts a Vendor/Model separator spelling of the catalog id (issue 1122)", async () => {
        fetchSpy.mockImplementation((async () => modelResponse("BAAI/bge-m3")) as FetchLike);
        const provider = new OpenAICompatibleEmbeddingProvider({
            endpoint: "http://127.0.0.1:65535",
            model: "baai-bge-m3",
        });
        const result = await provider.embed("text");
        expect(result).not.toBeNull();
        expect(provider._getFailureCount()).toBe(0);
    });

    test("accepts when the endpoint omits the model field (cannot compare)", async () => {
        fetchSpy.mockImplementation(
            (async () =>
                new Response(JSON.stringify({ data: [{ embedding: [0.1, 0.2, 0.3] }] }), {
                    status: 200,
                    headers: { "content-type": "application/json" },
                })) as FetchLike,
        );
        const provider = new OpenAICompatibleEmbeddingProvider({
            endpoint: "http://127.0.0.1:65535",
            model: "any-model",
        });
        const result = await provider.embed("text");
        expect(result).not.toBeNull();
        expect(provider._getFailureCount()).toBe(0);
    });
});

describe("OpenAICompatibleEmbeddingProvider classified failures", () => {
    let fetchSpy: ReturnType<typeof spyOn<typeof globalThis, "fetch">>;

    beforeEach(() => {
        fetchSpy = spyOn(globalThis, "fetch");
    });
    afterEach(() => {
        fetchSpy.mockRestore();
    });

    test.each([
        {
            name: "router namespace rewrite is a substitution rejection",
            model: "baai/bge-m3-embedding",
            response: new Response(
                JSON.stringify({ model: "bge-m3", data: [{ embedding: [0.1, 0.2] }] }),
                { status: 200 },
            ),
            failureClass: "substitution_rejected",
            reason: "served model 'bge-m3' does not match requested 'baai/bge-m3-embedding' (substitution guard)",
        },
        {
            name: "HTTP failure includes a redacted body excerpt",
            model: "test-model",
            response: new Response(
                '{"error":"quota exhausted","api_key":"sk-abcdefghijklmnopqrstuvwxyz0123456789ABCDEF"}',
                { status: 402 },
            ),
            failureClass: "http_error",
            reason: 'HTTP 402 from endpoint: {"error":"quota exhausted","api_key":"<REDACTED:api_key>"}',
        },
        {
            name: "empty data is a genuine empty result",
            model: "test-model",
            response: new Response(JSON.stringify({ object: "list", data: [] }), { status: 200 }),
            failureClass: "empty_result",
            reason: "response data[] was empty",
        },
        {
            name: "wrong envelope reports the available keys",
            model: "test-model",
            response: new Response(JSON.stringify({ object: "list", results: [] }), {
                status: 200,
            }),
            failureClass: "invalid_envelope",
            reason: "response had keys [object, results] but data[] was absent",
        },
    ])("$name", async ({ model, response, failureClass, reason }) => {
        fetchSpy.mockImplementation((async () => response) as FetchLike);
        const provider = new OpenAICompatibleEmbeddingProvider({
            endpoint: "http://127.0.0.1:65535",
            model,
        });

        expect(await provider.embed("text")).toBeNull();
        expect(provider.getLastFailureReason()).toEqual({
            class: failureClass,
            reason,
            retryable: failureClass === "empty_result",
        });
    });
});

describe("OpenAICompatibleEmbeddingProvider response ordering", () => {
    let fetchSpy: ReturnType<typeof spyOn<typeof globalThis, "fetch">>;

    beforeEach(() => {
        fetchSpy = spyOn(globalThis, "fetch");
    });
    afterEach(() => {
        fetchSpy.mockRestore();
    });

    function respondWith(data: unknown[]): void {
        fetchSpy.mockImplementation(
            (async () =>
                new Response(JSON.stringify({ data }), {
                    status: 200,
                    headers: { "content-type": "application/json" },
                })) as FetchLike,
        );
    }

    function provider(): OpenAICompatibleEmbeddingProvider {
        return new OpenAICompatibleEmbeddingProvider({
            endpoint: "http://127.0.0.1:65535",
            model: "text-embedding-3-small",
        });
    }

    test("places each vector by its data[].index, not its array position", async () => {
        respondWith([
            { index: 2, embedding: [2] },
            { index: 0, embedding: [0] },
            { index: 1, embedding: [1] },
        ]);

        const vectors = await provider().embedBatch(["zero", "one", "two"]);

        expect(vectors.map((vector) => (vector ? Array.from(vector) : null))).toEqual([
            [0],
            [1],
            [2],
        ]);
    });

    test("keeps array order when the endpoint sends no index", async () => {
        respondWith([{ embedding: [0] }, { embedding: [1] }]);

        const vectors = await provider().embedBatch(["zero", "one"]);

        expect(vectors.map((vector) => (vector ? Array.from(vector) : null))).toEqual([[0], [1]]);
    });

    test("accepts a Gemini batch with index zero omitted", async () => {
        respondWith([
            { embedding: [0] },
            { index: 1, embedding: [1] },
            { index: 2, embedding: [2] },
        ]);

        const vectors = await provider().embedBatch(["zero", "one", "two"]);

        expect(vectors.map((vector) => (vector ? Array.from(vector) : null))).toEqual([
            [0],
            [1],
            [2],
        ]);
    });

    test.each([
        {
            name: "three inputs",
            texts: ["zero", "one", "two"],
            data: [{ index: 2, embedding: [2] }, { embedding: [0] }, { index: 1, embedding: [1] }],
            expected: [[0], [1], [2]],
        },
        {
            name: "two inputs",
            texts: ["zero", "one"],
            data: [{ index: 1, embedding: [1] }, { embedding: [0] }],
            expected: [[0], [1]],
        },
    ])("places an out-of-order untagged vector at index zero ($name)", async ({
        texts,
        data,
        expected,
    }) => {
        respondWith(data);

        const vectors = await provider().embedBatch(texts);

        expect(vectors.map((vector) => (vector ? Array.from(vector) : null))).toEqual(expected);
    });

    test.each([
        {
            name: "duplicate explicit zero",
            data: [
                { index: 0, embedding: [0] },
                { index: 0, embedding: [1] },
            ],
        },
        {
            name: "out-of-range index",
            data: [
                { index: 0, embedding: [0] },
                { index: 5, embedding: [1] },
            ],
        },
        {
            name: "two omitted indexes beside a tagged vector",
            data: [{ embedding: [0] }, { index: 1, embedding: [1] }, { embedding: [2] }],
        },
        {
            name: "an omitted index beside explicit zero",
            data: [{ embedding: [0] }, { index: 0, embedding: [1] }],
        },
        {
            name: "a fractional index beside an omitted index",
            data: [{ embedding: [0] }, { index: 1.5, embedding: [1] }],
        },
        {
            name: "an out-of-range index beside an omitted index",
            data: [{ embedding: [0] }, { index: 2, embedding: [1] }],
        },
        {
            name: "null is not an omitted index",
            data: [
                { index: null, embedding: [0] },
                { index: 1, embedding: [1] },
            ],
        },
    ])("refuses a response whose indexes cannot be trusted ($name)", async ({ data }) => {
        respondWith(data);

        const instance = provider();
        const texts = data.map((_, index) => `input ${index}`);
        expect(await instance.embedBatch(texts)).toEqual(texts.map(() => null));
        expect(instance.getLastFailureReason()).toEqual({
            class: "invalid_envelope",
            reason: "response data[].index values were missing, duplicated or out of range",
            retryable: false,
        });
    });
});

describe("OpenAICompatibleEmbeddingProvider dimensions enforcement", () => {
    // A gateway/router that ignores `dimensions` answers with the model default
    // width. Storing that under an identity that declares 768 mixes two vector
    // spaces under one model_id, and cosineSimilarity returns 0 on length
    // mismatch — recall collapses silently instead of erroring.
    let fetchSpy: ReturnType<typeof spyOn<typeof globalThis, "fetch">>;

    beforeEach(() => {
        fetchSpy = spyOn(globalThis, "fetch");
    });
    afterEach(() => {
        fetchSpy.mockRestore();
    });

    function vectorsOfWidth(width: number, count = 1): Response {
        const body = {
            data: Array.from({ length: count }, () => ({
                embedding: Array.from({ length: width }, () => 0.1),
            })),
        };
        return new Response(JSON.stringify(body), {
            status: 200,
            headers: { "content-type": "application/json" },
        });
    }

    test("accepts a response whose width matches the requested dimensions", async () => {
        fetchSpy.mockImplementation((async () => vectorsOfWidth(768)) as FetchLike);
        const provider = new OpenAICompatibleEmbeddingProvider({
            endpoint: "http://127.0.0.1:65535",
            model: "qwen/qwen3-embedding-8b",
            dimensions: 768,
        });

        const vector = await provider.embed("text");

        expect(vector).not.toBeNull();
        expect(vector?.length).toBe(768);
        expect(provider.getLastFailureReason()).toBeNull();
    });

    test("rejects the whole batch when the endpoint returned another width", async () => {
        fetchSpy.mockImplementation((async () => vectorsOfWidth(4096, 2)) as FetchLike);
        const provider = new OpenAICompatibleEmbeddingProvider({
            endpoint: "http://127.0.0.1:65535",
            model: "qwen/qwen3-embedding-8b",
            dimensions: 768,
        });

        expect(await provider.embedBatch(["zero", "one"])).toEqual([null, null]);
        expect(provider.getLastFailureReason()).toEqual({
            class: "invalid_envelope",
            reason: "requested dimensions=768 but endpoint returned 4096-dim vectors; the endpoint may not support the dimensions parameter for this model",
            retryable: false,
        });
    });

    test("does not police width when no dimensions were requested", async () => {
        fetchSpy.mockImplementation((async () => vectorsOfWidth(4096)) as FetchLike);
        const provider = new OpenAICompatibleEmbeddingProvider({
            endpoint: "http://127.0.0.1:65535",
            model: "qwen/qwen3-embedding-8b",
        });

        const vector = await provider.embed("text");

        expect(vector?.length).toBe(4096);
        expect(provider.getLastFailureReason()).toBeNull();
    });

    test("different widths produce different model identities (no shared vector space)", () => {
        const base = {
            provider: "openai-compatible" as const,
            endpoint: "http://127.0.0.1:65535",
            model: "qwen/qwen3-embedding-8b",
        };
        const narrow = getEmbeddingProviderIdentity({ ...base, dimensions: 768 });
        const wide = getEmbeddingProviderIdentity({ ...base, dimensions: 4096 });
        const unset = getEmbeddingProviderIdentity(base);

        expect(narrow).not.toBe(wide);
        expect(narrow).not.toBe(unset);
        expect(wide).not.toBe(unset);
    });
});
