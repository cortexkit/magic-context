import { expect } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { inspectHostOpenFiles } from "./host-open-files";
import { buildMockHistorianPayload, historianRangeInRequest } from "./mock-historian";
import { MockProvider } from "./mock-provider/server";
import { openTestDb } from "./test-db";

const summary = "Retained work from before the provider refusal.";
export const coldRequestWordings = ["new session", "new input"] as const;
export const coldRequestCap = 35_000;
export const coldRequestModel = "mock-model";
const bytesPerMockToken = 5;
const ballast = "historic work and concrete decisions ";

function providerMessage(wording: (typeof coldRequestWordings)[number], tokens: number) {
    const format = new Intl.NumberFormat("en-US");
    const size = format.format(tokens);
    const cap = format.format(coldRequestCap);
    return wording === "new session"
        ? `At about ${size} tokens, this request is too large to start a new session (limit ${cap}). Please shorten the context or split it across several requests.`
        : `This request adds about ${size} new tokens to the session at once (limit ${cap} per request). Please shorten the new context or split it across several requests.`;
}

export const coldRequestConfig = {
    cache_ttl: "never",
    execute_threshold_tokens: { ["openai/" + coldRequestModel]: coldRequestCap },
    historian: { two_pass: false },
    dreamer: { disable: true },
    memory: { enabled: false },
    embedding: { provider: "off" },
    protected_tokens: 4_000,
};

export async function startColdRequestMock() {
    const mock = new MockProvider();
    const upstream = await mock.start();
    mock.setDefault({ text: "baseline answer", usage: { input_tokens: 0, output_tokens: 20 } });
    mock.addMatcher((body) => {
        const bounds = historianRangeInRequest(body);
        if (!bounds) return null;
        return {
            text: buildMockHistorianPayload({
                start: bounds.start,
                end: bounds.end,
                title: "Retained history",
                body: summary,
            }),
            usage: { input_tokens: 2_000, output_tokens: 20 },
        };
    });
    let wording: (typeof coldRequestWordings)[number] = "new session";
    const requests: Array<{ input: string; tokens: number; rejected: boolean }> = [];
    const proxy = Bun.serve({
        hostname: "127.0.0.1",
        port: 0,
        async fetch(request) {
            const body = request.method === "POST" ? await request.text() : undefined;
            if (body) {
                const payload = JSON.parse(body);
                if (payload.model === coldRequestModel) {
                    const input = JSON.stringify(payload.input ?? payload.messages);
                    // Use a provider-side size meter independent of the plugin's local estimate.
                    const tokens = Math.ceil(
                        Buffer.byteLength(
                            JSON.stringify({
                                input: payload.input ?? payload.messages,
                                instructions: payload.instructions,
                                tools: payload.tools,
                            }),
                        ) / bytesPerMockToken,
                    );
                    const rejected = tokens > coldRequestCap;
                    requests.push({ input, tokens, rejected });
                    if (rejected) {
                        return Response.json(
                            {
                                error: {
                                    message: providerMessage(wording, tokens),
                                    type: "invalid_request_error",
                                    code: "cold_request_too_large",
                                },
                            },
                            { status: 413 },
                        );
                    }
                }
            }
            const url = new URL(request.url);
            const headers = new Headers(request.headers);
            headers.delete("host");
            return fetch(`${upstream.baseURL}${url.pathname}${url.search}`, {
                method: request.method,
                headers,
                body,
            });
        },
    });
    return {
        mock,
        baseURL: `http://127.0.0.1:${proxy.port}`,
        setWording(value: typeof wording) {
            wording = value;
        },
        requests,
        async stop() {
            proxy.stop(true);
            await mock.stop();
        },
    };
}

type Session = { id: string; send(text: string): Promise<unknown> };
type SessionState = {
    detected_context_limit: number;
    detected_context_limit_model_key: string | null;
    detected_context_limit_provenance: string;
    needs_emergency_recovery: number;
    compartments: number;
};
export type ColdRequestMock = Awaited<ReturnType<typeof startColdRequestMock>>;

export async function assertColdRequestRecovery(
    fixture: {
        root: string;
        pid: number;
        hostDb: string;
        contextDir: string;
        log: string;
        provider: ColdRequestMock;
        events(id: string): unknown;
        session: Session;
        createOtherSession?(): Promise<Session>;
        switchModel?(id: string): Promise<void>;
    },
    wording: (typeof coldRequestWordings)[number],
) {
    const { provider, session } = fixture;
    const readState = (id = session.id): SessionState => {
        const db = openTestDb(join(fixture.contextDir, "context.db"), { readonly: true });
        try {
            return db
                .query<
                    SessionState,
                    [string]
                >(`SELECT detected_context_limit, detected_context_limit_model_key,
                detected_context_limit_provenance, needs_emergency_recovery,
                (SELECT count(*) FROM compartments WHERE session_id = session_meta.session_id) AS compartments
                FROM session_meta WHERE session_id = ?`)
                .get(id)!;
        } finally {
            db.close();
        }
    };
    const recoveryLogs = (id = session.id) =>
        readFileSync(fixture.log, "utf8")
            .split("\n")
            .filter(
                (line) =>
                    line.includes(id) &&
                    /overflow detected|overflow recovery flag|provider_overflow|recovery request admitted|emergency disarm|unknown provider usage|transform threshold/.test(
                        line,
                    ),
            );
    const baselineOffset = provider.requests.length;
    provider.setWording(wording);
    for (let i = 0; i < 6; i++) {
        await session.send(`COLD_RAW_${i}: ${ballast.repeat(400)}`);
    }
    const inventory = inspectHostOpenFiles(fixture.pid, fixture.root, fixture.hostDb);
    expect(inventory.databases).toContain(join(fixture.contextDir, "context.db"));
    console.log(`lsof -p ${inventory.pid}: ${JSON.stringify([...new Set(inventory.databases)])}`);
    const before = readState();
    expect(before).toMatchObject({
        detected_context_limit: 0,
        needs_emergency_recovery: 0,
        compartments: 0,
    });
    expect(provider.requests.slice(baselineOffset).filter((request) => request.rejected)).toEqual(
        [],
    );

    const prior = provider.requests
        .slice(baselineOffset)
        .findLast((request) => request.input.includes("COLD_RAW_5:"));
    if (!prior) throw new Error("Provider did not receive the last seed turn");
    const refusalMarker = "COLD_REFUSAL:";
    const fill = Math.ceil(
        ((coldRequestCap + 750 - prior.tokens) * bytesPerMockToken) / ballast.length,
    );
    const refusalOffset = provider.requests.length;
    const outcome = await session.send(`${refusalMarker} ${ballast.repeat(fill)}`);
    const refused = provider.requests.slice(refusalOffset).filter((request) => request.rejected);
    expect(refused).toHaveLength(1);
    expect(refused[0]!.input).toContain(refusalMarker);
    // Host wait and the plugin's independent event consumer can finish in either order.
    const deadline = Date.now() + 4_000;
    while (readState().needs_emergency_recovery !== 1 && Date.now() < deadline) await Bun.sleep(50);
    const afterRefusal = readState();
    console.log(
        JSON.stringify({
            id: session.id,
            before,
            afterRefusal,
            mockRefusedTokens: refused[0]!.tokens,
            outcome,
            events: fixture.events(session.id),
            log: recoveryLogs(),
        }),
    );
    expect(afterRefusal).toMatchObject({
        detected_context_limit: coldRequestCap,
        detected_context_limit_model_key: `openai/${coldRequestModel}`,
        detected_context_limit_provenance: "prompt_only",
        needs_emergency_recovery: 1,
        compartments: 0,
    });

    const resume = "Continue the work after the provider refusal";
    const offset = provider.requests.length;
    await session.send(resume);
    const resumed = provider.requests.slice(offset);
    const request = resumed.find(({ input }) => input.includes(resume));
    const recoveryDeadline = Date.now() + 4_000;
    const hasDisarm = (log: string[]) =>
        log.some((line) => /recovery request admitted|emergency disarm/.test(line));
    while (!hasDisarm(recoveryLogs()) && Date.now() < recoveryDeadline) await Bun.sleep(50);
    const afterRecovery = readState();
    const log = recoveryLogs();
    console.log(
        JSON.stringify({ id: session.id, afterRecovery, resumedTokens: request?.tokens, log }),
    );
    expect(afterRecovery).toMatchObject({
        detected_context_limit: coldRequestCap,
        needs_emergency_recovery: 0,
    });
    expect(afterRecovery.compartments).toBeGreaterThan(0);
    expect(resumed.filter((request) => request.rejected)).toEqual([]);
    if (!request) throw new Error("The recovery turn never reached the provider");
    expect(request.tokens).toBeLessThan(coldRequestCap);
    expect(request.input).toContain(summary);
    expect(request.input).not.toContain("COLD_RAW_0:");
    expect(hasDisarm(log)).toBe(true);
    expect(log.filter((line) => line.includes("transform threshold")).at(-1)).toContain(
        "mode=tokens threshold=90%",
    );

    if (fixture.createOtherSession) {
        const other = await fixture.createOtherSession();
        await other.send("This session did not see the other session's refusal.");
        expect(readState(other.id).detected_context_limit).toBe(0);
    }
    if (fixture.switchModel) {
        await fixture.switchModel(session.id);
        await session.send("Continue on a different model.");
        expect(readState()).toMatchObject({
            detected_context_limit: 0,
            detected_context_limit_model_key: null,
        });
    }
}
