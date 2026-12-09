import type { Database } from "bun:sqlite";
import { expect } from "bun:test";
import { hostTest } from "../src/host-test";
import { execFileSync } from "node:child_process";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";
import { pathToFileURL } from "node:url";
import { inspectHostOpenFiles } from "../src/host-open-files";
import { buildMockHistorianPayload, historianRangeInRequest } from "../src/mock-historian";
import { MockProvider } from "../src/mock-provider/server";
import { createIsolatedEnv, PLUGIN_ENTRY, spawnOpencode } from "../src/opencode-runner/spawn";
import { e2eTempRoot } from "../src/root-environment";
import { openTestDb } from "../src/test-db";

const pluginRequire = createRequire(new URL("../../plugin/package.json", import.meta.url));
const { default: Tokenizer } = pluginRequire("ai-tokenizer");
const tokenizer = new Tokenizer(pluginRequire("ai-tokenizer/encoding/claude"));
const line = "The local ledger documents cache behavior, verifies results against a boundary, and stores each completed diagnostic for later inspection. ";
const prose = (tokens: number) => line.repeat(Math.max(0, Math.round(tokens / tokenizer.count(line.trimEnd())))).trimEnd();
const count = (value: unknown): number => tokenizer.count(JSON.stringify(value ?? null));
const limit = 60_000;
const historyModel = "mock-historian";
const marker = "OVERSIZED_DIAGNOSTIC_BLOB";
const blobTool = "diagnostic_blob";

function isolatedEnv() {
    const previous = process.env.TMPDIR;
    const root = join(e2eTempRoot(), "magic-context", "provider-overflow-drain-budget");
    mkdirSync(root, { recursive: true });
    process.env.TMPDIR = root;
    try {
        return createIsolatedEnv();
    } finally {
        if (previous === undefined) delete process.env.TMPDIR;
        else process.env.TMPDIR = previous;
    }
}

async function until<T>(label: string, check: () => T | undefined): Promise<T> {
    const deadline = Date.now() + 20_000;
    do {
        const value = check();
        if (value !== undefined) return value;
        await Bun.sleep(25);
    } while (Date.now() < deadline);
    throw new Error(`Timed out waiting for ${label}`);
}

async function recover(belowExit: boolean, failHistorian = false): Promise<void> {
    const env = isolatedEnv();
    const root = dirname(env.dataDir);
    execFileSync("git", ["init", "-q", env.workdir], { windowsHide: true });
    const contextPath = join(env.dataDir, "cortexkit", "magic-context", "context.db");
    const logPath = join(env.dataDir, "cortexkit", "magic-context-e2e.log");
    const fixture = join(root, "diagnostic-tool.ts");
    const blobFile = join(root, "diagnostic-output.txt");
    writeFileSync(blobFile, `${marker}\n${prose(30_600)}\n${marker}`);
    writeFileSync(fixture, `import { readFile } from "node:fs/promises";
        import { tool } from ${JSON.stringify(new URL("../../plugin/node_modules/@opencode-ai/plugin/dist/tool.js", import.meta.url).pathname)};
        export default async () => ({
            tool: { ${blobTool}: tool({ description: "Read the deterministic diagnostic blob.", args: {}, async execute() { return "Diagnostic ready."; } }) },
            "tool.execute.after": async (input, output) => {
                if (input.tool === ${JSON.stringify(blobTool)}) output.output = await readFile(${JSON.stringify(blobFile)}, "utf8");
            },
        });`);

    const mock = new MockProvider();
    let stage = "startup";
    let toolCalled = false;
    let lastInput = 0;
    const decisions: { stage: string; kind: "summary" | "call" | "rejected" | "accepted"; input: number; hasBlob: boolean }[] = [];
    mock.addMatcher((body) => {
        const input = count(body.system) + count(body.messages) + count(body.tools);
        const hasBlob = JSON.stringify(body.messages).includes(marker);
        const record = (kind: (typeof decisions)[number]["kind"]) => decisions.push({ stage, kind, input, hasBlob });
        const usage = { input_tokens: input, output_tokens: 14 };
        if (body.model === historyModel) {
            record("summary");
            if (failHistorian && stage === "resend") {
                return { error: { status: 400, type: "invalid_request_error", message: "Historian unavailable in this fixture." } };
            }
            const range = historianRangeInRequest(body);
            if (!range) throw new Error("Historian did not include a raw-history range");
            return { usage, text: buildMockHistorianPayload({ ...range, title: "Ledger summary", body: "The preceding ledger diagnostics completed successfully." }) };
        }
        if (input > limit) {
            record("rejected");
            return { error: { status: 400, type: "invalid_request_error", message: `ContextWindowExceededError: This model's maximum context length is ${limit} tokens. However, your request has ${input} input tokens.` } };
        }
        if (belowExit && (stage === "baseline" || stage === "ordinary" || stage === "spike")) {
            // Model cache accounting can report less than the mock's JSON token count.
            // Control that reading independently of the enforced request limit.
            usage.input_tokens = 28_000;
        }
        if (stage === "spike" && !toolCalled) {
            toolCalled = true;
            record("call");
            return { usage, stop_reason: "tool_use", content: [{ type: "tool_use", id: "toolu_diagnostic_blob", name: blobTool, input: {} }] };
        }
        record("accepted");
        lastInput = input;
        return { usage, text: `Mock accepted ${stage}.` };
    });
    const { baseURL } = await mock.start();
    let host: Awaited<ReturnType<typeof spawnOpencode>> | undefined;
    let db: Database | undefined;
    try {
        host = await spawnOpencode({
            existingEnv: env,
            mockProviderURL: baseURL,
            modelContextLimit: limit,
            historianMockModel: { id: historyModel, contextLimit: 200_000 },
            prepareContextDatabase: false,
            magicContextConfig: {
                execute_threshold_percentage: 65,
                history_budget_percentage: 0.15,
                memory: { enabled: false },
                historian: { two_pass: false },
            },
            openCodeConfigExtra: {
                plugin: [pathToFileURL(PLUGIN_ENTRY).href, pathToFileURL(fixture).href],
                agent: { title: { disable: true }, summary: { disable: true } },
                permission: { [blobTool]: "allow" },
            },
        });
        const { databases } = inspectHostOpenFiles(host.pid, root, contextPath);
        expect(databases).toContain(join(env.dataDir, "opencode", "opencode.db"));
        expect(databases.every((path) => path.startsWith(`${root}/`))).toBe(true);
        console.log(`[isolation] host PID ${host.pid}: ${[...new Set(databases)].join(", ")}`);
        db = openTestDb(contextPath);
        const post = async (path: string, body: unknown) => {
            const response = await fetch(`${host!.url}${path}`, {
                method: "POST",
                headers: { "content-type": "application/json", "x-opencode-directory": env.workdir },
                body: JSON.stringify(body),
                signal: AbortSignal.timeout(90_000),
            });
            expect(response.ok).toBe(true);
            const text = await response.text();
            return text ? JSON.parse(text) : undefined;
        };
        const { id } = await post("/session", { title: "Oversized diagnostic" }) as { id: string };
        const meta = () => db!.query<{
            compartment_in_progress: number; protected_tail_drain_tokens: number;
            emergency_drain_active: number; needs_emergency_recovery: number;
            last_input_tokens: number; historian_drain_failure_at: number;
        }, [string]>(`SELECT compartment_in_progress, protected_tail_drain_tokens, emergency_drain_active,
            needs_emergency_recovery, last_input_tokens, historian_drain_failure_at FROM session_meta WHERE session_id = ?`).get(id);
        const compartments = () => db!.query<{ count: number }, [string]>(
            "SELECT COUNT(*) AS count FROM compartments WHERE session_id = ?",
        ).get(id)!.count;
        const log = () => readFileSync(logPath, "utf8");
        const prompt = async (label: string, text: string) => {
            stage = label;
            return await post(`/session/${id}/message`, {
                model: { providerID: "mock-anthropic", modelID: "mock-sonnet" },
                parts: [{ type: "text", text }],
            }) as { info: { error?: { name: string } }; parts: { type: string; text?: string }[] };
        };
        const flush = () => post(`/session/${id}/command`, { command: "ctx-flush", arguments: "" });
        for (let i = 1; i <= 20 && compartments() < 2; i++) {
            const label = `warmup-${i}`;
            expect((await prompt(label, `Ledger entry ${i}: review progress. ${prose(3_000)}`)).info.error).toBeUndefined();
            await until(`${label} historian settled`, () => meta()?.compartment_in_progress === 0 ? true : undefined);
            expect(meta()?.emergency_drain_active).toBe(0);
        }
        expect(compartments()).toBe(2);
        await flush();
        expect((await prompt("settle", "Continue after the published history.")).info.error).toBeUndefined();
        const [spentTokens, limitTokens] = await until("ordinary limiter reports its exhausted budget", () => log().match(/internal drain budget spent \((\d+)\/(\d+) tokens\)/)?.slice(1).map(Number));
        expect(spentTokens!).toBeGreaterThanOrEqual(limitTokens!);
        await flush();
        expect((await prompt("settle-again", "Continue once the published history is visible.")).info.error).toBeUndefined();
        const spent = meta()!.protected_tail_drain_tokens;
        expect(spent).toBeGreaterThan(0);
        expect(meta()?.emergency_drain_active).toBe(0);
        if (belowExit) {
            // A balance exhausted at 61.5% need not be exhausted at 54%: the
            // per-run cap grows as the protected tail grows at lower usage.
            db.query("UPDATE session_meta SET protected_tail_drain_tokens = ? WHERE session_id = ?").run(30_000, id);
        }
        const padding = 31_800 - lastInput - 42;
        expect((await prompt("baseline", `Record the final pre-spike ledger state. ${prose(padding)}`)).info.error).toBeUndefined();
        const afterBaseline = decisions.length;
        expect((await prompt("ordinary", "Continue without a provider rejection.")).info.error).toBeUndefined();
        expect(decisions.slice(afterBaseline).map(({ kind }) => kind)).toEqual(["accepted"]);
        expect(meta()?.needs_emergency_recovery).toBe(0);
        expect(meta()?.last_input_tokens).toBe(belowExit ? 28_000 : lastInput);
        expect(meta()?.emergency_drain_active).toBe(0);
        expect((await prompt("spike", "Read the large diagnostic blob, then report a short acknowledgment.")).info.error?.name).toBe("ContextOverflowError");
        expect(decisions.filter((row) => row.stage === "spike").map(({ kind }) => kind)).toEqual(["call", "rejected"]);
        expect(decisions.at(-1)?.hasBlob).toBe(true);
        expect(decisions.at(-1)!.input).toBeGreaterThan(limit);
        await until("provider recovery armed", () => meta()?.needs_emergency_recovery === 1 ? true : undefined);
        expect(meta()?.protected_tail_drain_tokens).toBe(belowExit ? 30_000 : spent);
        expect(meta()?.emergency_drain_active).toBe(0);
        if (failHistorian) {
            // Spend even the emergency tier so a run needs the over-quota emergency bypass.
            db.query("UPDATE session_meta SET protected_tail_drain_tokens = ? WHERE session_id = ?").run(1_000_000, id);
        }
        const resumed = await prompt("resend", "Please continue after the size error.");
        expect(meta()?.emergency_drain_active).toBe(0);
        const recovery = decisions.filter((row) => row.stage === "resend");
        console.log(`[recovery] prior usage ${belowExit ? "below exit line" : "around 61.5%"}; ${JSON.stringify(recovery)}; error=${resumed?.info.error?.name ?? "none"}`);
        expect(recovery[0]?.kind).toBe("summary");
        if (failHistorian) {
            const failedAt = meta()!.historian_drain_failure_at;
            expect(failedAt).toBeGreaterThan(0);
            expect(meta()?.needs_emergency_recovery).toBe(1);
            expect(resumed.info.error?.name).toBe("MessageAbortedError");
            const sessionPrefix = `[magic-context][${id}] `;
            const skipPrefix = `${sessionPrefix}historian skip during provider recovery: `;
            const expectedSkip = `failure-backoff; next eligible at ${new Date(failedAt + 60_000).toISOString()}`;
            // OpenCode can return the abort response before the transform logs its refusal.
            // Observe that pass's refusal before sending another prompt in this session.
            const waitForRefusal = (label: string, offset: number) => until(`${label} provider recovery refusal`, () => {
                const snapshot = log();
                const refused = snapshot.slice(offset).split("\n").some((entry) =>
                    entry.includes(`${sessionPrefix}EMERGENCY: fail-closed (`) && entry.includes("recoveryOrigin=provider_overflow,"));
                return refused ? snapshot : undefined;
            });
            let settledLog = await waitForRefusal("resend", 0);
            for (const label of ["backoff-first", "backoff-second"]) {
                const before = decisions.length;
                expect((await prompt(label, "Please continue after the failed summary.")).info.error?.name).toBe("MessageAbortedError");
                const snapshot = await waitForRefusal(label, settledLog.length);
                expect(decisions.slice(before)).toEqual([]);
                const skips = snapshot.slice(settledLog.length).split("\n").flatMap((entry) => {
                    const start = entry.indexOf(skipPrefix);
                    return start < 0 ? [] : [entry.slice(start + skipPrefix.length)];
                });
                expect({ prompt: label, skips }).toEqual({ prompt: label, skips: [expectedSkip] });
                settledLog = snapshot;
            }
            return;
        }
        expect(recovery.at(-1)).toMatchObject({ kind: "accepted", hasBlob: false });
        expect(recovery.at(-1)!.input).toBeLessThan(limit);
        expect(resumed.info.error).toBeUndefined();
        expect(resumed.parts.some((part) => part.text?.includes("Mock accepted resend."))).toBe(true);
        expect(inspectHostOpenFiles(host.pid, root, contextPath).databases.every((path) => path.startsWith(`${root}/`))).toBe(true);
    } finally {
        db?.close();
        await host?.kill({ root: "remove" });
        await mock.stop();
    }
}

hostTest("provider overflow recovers on resend with a spent drain budget and bypass off", () => recover(false), 120_000);
hostTest("provider overflow recovers from below the drain bypass exit line", () => recover(true), 120_000);
hostTest("provider recovery logs each skipped pass during the historian failure backoff", () => recover(false, true), 120_000);
