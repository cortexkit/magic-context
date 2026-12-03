import { expect, spyOn, test } from "bun:test";
import {
    ProviderRefusalCounts,
    type ProviderRefusalPass,
    readOpenCodeRefusalMessage,
    snapshotRefusalHistory,
} from "../../hooks/magic-context/provider-refusal-count";
import { V2HttpRefusalCounts } from "./http-refusal-count";

// A count is used only by a pass that shows the refused request's messages again.
// Every pass here sees the same one-message history unless a test says otherwise.
const HISTORY = snapshotRefusalHistory(
    [{ info: { role: "user" }, parts: [{ type: "text", text: "Inspect the reports." }] }],
    readOpenCodeRefusalMessage,
);

function begin(
    counts: ProviderRefusalCounts,
    ...args: Parameters<ProviderRefusalCounts["begin"]>
): ProviderRefusalPass {
    const pass = counts.begin(...args);
    pass.observeHistory(HISTORY);
    return pass;
}

const sessionID = "ses-860";
const model = { providerID: "litellm", id: "claude-test" };
const modelKey = `${model.providerID}/${model.id}`;

function request(body: unknown): Request {
    return new Request("https://provider.invalid/v1/chat/completions", {
        method: "POST",
        body: JSON.stringify(body),
    });
}

function refusal(): Response {
    return new Response(JSON.stringify({ error: { code: "context_length_exceeded" } }), {
        status: 400,
    });
}

test("the bound HTTP response supplies the rejected count instead of the plugin draft", async () => {
    const counts = new ProviderRefusalCounts();
    const http = new V2HttpRefusalCounts(counts);
    begin(counts, sessionID).save("litellm/claude-test", 5);
    const submitted = request({
        messages: [{ role: "system", content: "provider system ".repeat(100) }],
    });
    await http.capture({ sessionID, model, request: submitted });
    await submitted.text();
    await http.observe(
        { sessionID, model, request: submitted, response: refusal() },
        await refusal().text(),
    );
    expect(begin(counts, sessionID).take("litellm/claude-test")).toBeGreaterThan(50);
});

test("a delayed HTTP refusal does not attach to a replacement context pass", async () => {
    const counts = new ProviderRefusalCounts();
    const http = new V2HttpRefusalCounts(counts);
    begin(counts, sessionID).save("litellm/claude-test", 5);
    const submitted = request({ messages: [] });
    await http.capture({ sessionID, model, request: submitted });
    begin(counts, sessionID).save("litellm/claude-test", 25);
    await http.observe(
        { sessionID, model, request: submitted, response: refusal() },
        await refusal().text(),
    );
    expect(begin(counts, sessionID).take("litellm/claude-test")).toBeUndefined();
});

test("an HTTP continuation with implicit provider history cannot supply a complete count", async () => {
    const counts = new ProviderRefusalCounts();
    const http = new V2HttpRefusalCounts(counts);
    begin(counts, sessionID).save("litellm/claude-test", 5);
    const submitted = request({
        input: [{ role: "user", content: "Continue" }],
        previous_response_id: "old",
    });
    await http.capture({ sessionID, model, request: submitted });
    counts.refusal(sessionID, "litellm/claude-test");
    await http.observe(
        { sessionID, model, request: submitted, response: refusal() },
        await refusal().text(),
    );
    expect(begin(counts, sessionID).take("litellm/claude-test")).toBeUndefined();
});

test("an accepted HTTP retry clears both the refused and draft counts and releases its stream", async () => {
    const counts = new ProviderRefusalCounts();
    const http = new V2HttpRefusalCounts(counts);
    const pass = begin(counts, sessionID);
    pass.save(modelKey, 200);
    counts.refusal(sessionID, modelKey, pass, 300);
    const retry = request({ messages: [] });
    const copy = retry.clone();
    spyOn(retry, "clone").mockReturnValue(copy);
    http.capture({ sessionID, model, request: retry });
    await http.observe({ sessionID, model, request: retry, response: new Response("OK") }, "");
    expect(copy.bodyUsed).toBe(true);
    expect(counts.latest(sessionID)).toBeUndefined();
    counts.refusal(sessionID, modelKey, pass, 400);
    expect(begin(counts, sessionID).take(modelKey)).toBeUndefined();
});

test("an accepted HTTP response prevents a later stream error from arming the prepared draft", async () => {
    const counts = new ProviderRefusalCounts();
    const http = new V2HttpRefusalCounts(counts);
    begin(counts, sessionID).save(modelKey, 200);
    const submitted = request({ messages: [] });
    http.capture({ sessionID, model, request: submitted });
    await http.observe({ sessionID, model, request: submitted, response: new Response("OK") }, "");
    counts.refusal(sessionID, modelKey);
    expect(begin(counts, sessionID).take(modelKey)).toBeUndefined();
});

test.each([
    { sessionID: "other-session", model },
    { sessionID, model: { ...model, id: "other-model" } },
])("a mismatched HTTP response cannot arm the captured request: %j", async (reply) => {
    const counts = new ProviderRefusalCounts();
    const http = new V2HttpRefusalCounts(counts);
    begin(counts, sessionID).save(modelKey, 200);
    const submitted = request({ messages: [] });
    http.capture({ sessionID, model, request: submitted });
    expect(
        await http.observe(
            { ...reply, request: submitted, response: refusal() },
            await refusal().text(),
        ),
    ).toBe(true);
    expect(begin(counts, sessionID).take(modelKey)).toBeUndefined();
});

test("a non-size HTTP response releases the cloned body without reading it", async () => {
    const counts = new ProviderRefusalCounts();
    const http = new V2HttpRefusalCounts(counts);
    begin(counts, sessionID).save(modelKey, 200);
    const submitted = request({ messages: [] });
    const copy = submitted.clone();
    spyOn(submitted, "clone").mockReturnValue(copy);
    const read = spyOn(copy, "json");
    http.capture({ sessionID, model, request: submitted });
    await http.observe(
        { sessionID, model, request: submitted, response: new Response("Down", { status: 503 }) },
        "Down",
    );
    expect(read).not.toHaveBeenCalled();
    expect(copy.bodyUsed).toBe(true);
});

test("an aborted HTTP attempt releases the clone without waiting for a response", () => {
    const counts = new ProviderRefusalCounts();
    const http = new V2HttpRefusalCounts(counts);
    begin(counts, sessionID);
    const controller = new AbortController();
    const submitted = new Request("https://provider.invalid", {
        method: "POST",
        body: "{}",
        signal: controller.signal,
    });
    const copy = submitted.clone();
    spyOn(submitted, "clone").mockReturnValue(copy);
    http.capture({ sessionID, model, request: submitted });
    controller.abort();
    expect(copy.bodyUsed).toBe(true);
});

test("an HTTP request with an opaque tool catalogue cannot supply a complete count", async () => {
    const counts = new ProviderRefusalCounts();
    const http = new V2HttpRefusalCounts(counts);
    begin(counts, sessionID).save(modelKey, 200);
    const submitted = request({ messages: [], tools: { ref: "server-catalog" } });
    http.capture({ sessionID, model, request: submitted });
    await http.observe(
        { sessionID, model, request: submitted, response: refusal() },
        await refusal().text(),
    );
    expect(begin(counts, sessionID).take(modelKey)).toBeUndefined();
});

test("the HTTP refusal counts a 150 KB PNG as image tokens, not base64 tokens", async () => {
    const bytes = new Uint8Array(150_000);
    let seed = 1342;
    for (let i = 0; i < bytes.length; i++) {
        seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
        bytes[i] = seed >>> 24;
    }
    bytes.set([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
    const header = new DataView(bytes.buffer);
    header.setUint32(16, 750);
    header.setUint32(20, 750);
    const counts = new ProviderRefusalCounts();
    const http = new V2HttpRefusalCounts(counts);
    begin(counts, sessionID);
    const submitted = request({
        messages: [
            {
                role: "user",
                content: [
                    {
                        type: "image",
                        source: {
                            type: "base64",
                            media_type: "image/png",
                            data: Buffer.from(bytes).toString("base64"),
                        },
                    },
                ],
            },
        ],
    });
    http.capture({ sessionID, model, request: submitted });
    await submitted.text();
    await http.observe(
        { sessionID, model, request: submitted, response: refusal() },
        await refusal().text(),
    );
    const tokens = begin(counts, sessionID).take(modelKey);
    expect(tokens).toBeGreaterThanOrEqual(750);
    expect(tokens).toBeLessThan(850);
});

test("an uncountable HTTP size refusal releases the pass's raw history snapshot", async () => {
    const counts = new ProviderRefusalCounts();
    const http = new V2HttpRefusalCounts(counts);
    begin(counts, sessionID).save(modelKey, 5);
    const submitted = request({
        input: [{ role: "user", content: "Continue" }],
        previous_response_id: "old",
    });
    await http.capture({ sessionID, model, request: submitted });
    expect(counts.retainsHistorySnapshot(sessionID)).toBe(true);
    await http.observe(
        { sessionID, model, request: submitted, response: refusal() },
        await refusal().text(),
    );
    expect(counts.retainsHistorySnapshot(sessionID)).toBe(false);
});
