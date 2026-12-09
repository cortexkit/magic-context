import type { Database } from "bun:sqlite";
import { expect } from "bun:test";
import { hostTest } from "../src/host-test";
import { execFileSync } from "node:child_process";
import {
	existsSync,
	mkdirSync,
	readdirSync,
	readFileSync,
	writeFileSync,
} from "node:fs";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";
import { pathToFileURL } from "node:url";
import {
	parseRpcPortFile,
	rpcPortDirsForLookup,
} from "../../plugin/src/shared/rpc-utils";
import { inspectHostOpenFiles } from "../src/host-open-files";
import {
	buildMockHistorianPayload,
	historianRangeInRequest,
} from "../src/mock-historian";
import { MockProvider } from "../src/mock-provider/server";
import {
	createIsolatedEnv,
	PLUGIN_ENTRY,
	spawnOpencode,
} from "../src/opencode-runner/spawn";
import { e2eTempRoot } from "../src/root-environment";
import { openTestDb } from "../src/test-db";

const pluginRequire = createRequire(
	new URL("../../plugin/package.json", import.meta.url),
);
const { default: Tokenizer } = pluginRequire("ai-tokenizer");
const tokenizer = new Tokenizer(pluginRequire("ai-tokenizer/encoding/claude"));
const line =
	"The local ledger documents cache behavior, verifies results against a boundary, and stores each completed diagnostic for later inspection. ";
const prose = (tokens: number) =>
	line
		.repeat(Math.max(0, Math.round(tokens / tokenizer.count(line.trimEnd()))))
		.trimEnd();
const count = (value: unknown): number =>
	tokenizer.count(JSON.stringify(value ?? null));
const limit = 60_000;
const historyModel = "mock-historian";
const marker = "OVERSIZED_DIAGNOSTIC_BLOB";
const blobTool = "diagnostic_blob";
const hint =
	"The provider rejected this request as too large. Send your message again; Magic Context makes room first.";

function isolatedEnv() {
	const previous = process.env.TMPDIR;
	const root = join(e2eTempRoot(), "magic-context", "review-repeat-rejection");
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

async function scenario(tightLimit: number): Promise<void> {
	const env = isolatedEnv();
	const root = dirname(env.dataDir);
	execFileSync("git", ["init", "-q", env.workdir], { windowsHide: true });
	const contextPath = join(
		env.dataDir,
		"cortexkit",
		"magic-context",
		"context.db",
	);
	const logPath = join(env.dataDir, "cortexkit", "magic-context-e2e.log");
	const fixture = join(root, "diagnostic-tool.ts");
	const blobFile = join(root, "diagnostic-output.txt");
	writeFileSync(blobFile, `${marker}\n${prose(30_600)}\n${marker}`);
	writeFileSync(
		fixture,
		`import { readFile } from "node:fs/promises";
        import { tool } from ${JSON.stringify(new URL("../../plugin/node_modules/@opencode-ai/plugin/dist/tool.js", import.meta.url).pathname)};
        export default async () => ({
            tool: { ${blobTool}: tool({ description: "Read the deterministic diagnostic blob.", args: {}, async execute() { return "Diagnostic ready."; } }) },
            "tool.execute.after": async (input, output) => {
                if (input.tool === ${JSON.stringify(blobTool)}) output.output = await readFile(${JSON.stringify(blobFile)}, "utf8");
            },
        });`,
	);

	const mock = new MockProvider();
	let stage = "startup";
	let toolCalled = false;
	let lastInput = 0;
	let tight = false;
	const decisions: {
		stage: string;
		kind: string;
		input: number;
		hasBlob: boolean;
	}[] = [];
	mock.addMatcher((body) => {
		const input = count(body.system) + count(body.messages) + count(body.tools);
		const hasBlob = JSON.stringify(body.messages).includes(marker);
		const record = (kind: string) =>
			decisions.push({ stage, kind, input, hasBlob });
		const usage = { input_tokens: input, output_tokens: 14 };
		if (body.model === historyModel) {
			record("summary");
			const range = historianRangeInRequest(body);
			if (!range)
				throw new Error("Historian did not include a raw-history range");
			return {
				usage,
				text: buildMockHistorianPayload({
					...range,
					title: "Ledger summary",
					body: "The preceding ledger diagnostics completed successfully.",
				}),
			};
		}
		if (input > limit) {
			record("rejected");
			return {
				error: {
					status: 400,
					type: "invalid_request_error",
					message: `ContextWindowExceededError: This model's maximum context length is ${limit} tokens. However, your request has ${input} input tokens.`,
				},
			};
		}
		if (tight && input > tightLimit) {
			record("rejected-413");
			return {
				error: {
					status: 413,
					type: "request_too_large",
					message: "413 Request Entity Too Large",
				},
			};
		}
		if (stage === "spike" && !toolCalled) {
			toolCalled = true;
			record("call");
			return {
				usage,
				stop_reason: "tool_use",
				content: [
					{
						type: "tool_use",
						id: "toolu_diagnostic_blob",
						name: blobTool,
						input: {},
					},
				],
			};
		}
		record("accepted");
		lastInput = input;
		return { usage, text: `Mock accepted ${stage}.` };
	});
	const { baseURL } = await mock.start();
	let host: Awaited<ReturnType<typeof spawnOpencode>> | undefined;
	let db: Database | undefined;
	let socket: WebSocket | undefined;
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
		expect(databases.every((path) => path.startsWith(`${root}/`))).toBe(true);
		expect(databases).toContain(join(env.dataDir, "opencode", "opencode.db"));
		console.log(
			`[isolation] host PID ${host.pid}: ${[...new Set(databases)].join(", ")}`,
		);
		db = openTestDb(contextPath);
		const post = async (path: string, body: unknown) => {
			const response = await fetch(`${host!.url}${path}`, {
				method: "POST",
				headers: {
					"content-type": "application/json",
					"x-opencode-directory": env.workdir,
				},
				body: JSON.stringify(body),
				signal: AbortSignal.timeout(110_000),
			});
			expect(response.ok).toBe(true);
			const text = await response.text();
			return text ? JSON.parse(text) : undefined;
		};
		const { id } = (await post("/session", {
			title: "Oversized diagnostic",
		})) as { id: string };
		const meta = () =>
			db!
				.query<Record<string, number>, [string]>(
					`SELECT compartment_in_progress, protected_tail_drain_tokens, protected_tail_drain_window_started_at, emergency_drain_active,
                 needs_emergency_recovery, last_input_tokens, last_context_percentage, detected_context_limit, historian_drain_failure_at FROM session_meta WHERE session_id = ?`,
				)
				.get(id);
		const compartments = () =>
			db!
				.query<{ count: number }, [string]>(
					"SELECT COUNT(*) AS count FROM compartments WHERE session_id = ?",
				)
				.get(id)!.count;
		const log = () => readFileSync(logPath, "utf8");
		const prompt = async (name: string, text: string) => {
			stage = name;
			return (await post(`/session/${id}/message`, {
				model: { providerID: "mock-anthropic", modelID: "mock-sonnet" },
				parts: [{ type: "text", text }],
			})) as {
				info: { error?: { name: string; data?: { message?: string } } };
				parts: { type: string; text?: string }[];
			};
		};
		const flush = () =>
			post(`/session/${id}/command`, { command: "ctx-flush", arguments: "" });
		for (let i = 1; i <= 20 && compartments() < 2; i++) {
			expect(
				(
					await prompt(
						`warmup-${i}`,
						`Ledger entry ${i}: review progress. ${prose(3_000)}`,
					)
				).info.error,
			).toBeUndefined();
			await until(`warmup-${i} settled`, () =>
				meta()?.compartment_in_progress === 0 ? true : undefined,
			);
			expect(meta()?.emergency_drain_active).toBe(0);
		}
		expect(compartments()).toBe(2);
		await flush();
		expect(
			(await prompt("settle", "Continue after the published history.")).info
				.error,
		).toBeUndefined();
		await flush();
		expect(
			(
				await prompt(
					"settle-again",
					"Continue once the published history is visible.",
				)
			).info.error,
		).toBeUndefined();
		const padding = 31_800 - lastInput - 42;
		expect(
			(
				await prompt(
					"baseline",
					`Record the final pre-spike ledger state. ${prose(padding)}`,
				)
			).info.error,
		).toBeUndefined();
		const rpc = await until("host RPC discovery", () => {
			for (const dir of rpcPortDirsForLookup(
				dirname(contextPath),
				env.workdir,
			)) {
				if (!existsSync(dir)) continue;
				for (const file of readdirSync(dir).filter((name) =>
					/^port-.*\.json$/.test(name),
				)) {
					const record = parseRpcPortFile(
						readFileSync(join(dir, file), "utf8"),
					);
					if (record) return record;
				}
			}
		});
		const BunWebSocket = WebSocket as unknown as new (
			url: string,
			options: { headers: Record<string, string> },
		) => WebSocket;
		socket = new BunWebSocket(`ws://127.0.0.1:${rpc.port}/ws`, {
			headers: { Authorization: `Bearer ${rpc.token}` },
		});
		const frames: {
			type: string;
			notification?: { payload?: { message?: string } };
		}[] = [];
		socket.addEventListener("message", ({ data }) =>
			frames.push(JSON.parse(String(data))),
		);
		const hello = async () => {
			const from = frames.length;
			socket!.send(
				JSON.stringify({
					type: "hello",
					token: rpc.token,
					protocol: 2,
					sessionId: id,
				}),
			);
			await until("terminal notification sink acknowledgment", () =>
				frames.slice(from).find((frame) => frame.type === "hello-ack"),
			);
		};
		await until("terminal socket open", () =>
			socket!.readyState === WebSocket.OPEN ? true : undefined,
		);
		await hello();
		const hintCount = () =>
			frames.filter(
				({ notification }) => notification?.payload?.message === hint,
			).length;
		const spike = await prompt(
			"spike",
			"Read the large diagnostic blob, then report a short acknowledgment.",
		);
		expect(spike.info.error?.name).toBe("ContextOverflowError");
		await until("provider recovery armed", () =>
			meta()?.needs_emergency_recovery === 1 ? true : undefined,
		);
		await until("first rejection hint", () =>
			hintCount() === 1 ? true : undefined,
		);
		const hintCounts = [hintCount()];
		const diagnostic = `[magic-context][${id}] provider rejected a request sent after recovery; no older history is left to summarize`;
		const diagnosticCounts: number[] = [];
		tight = true;
		let handledLog = log();
		for (const name of ["resend-1", "resend-2", "resend-3"]) {
			const offset = handledLog.length;
			const result = await prompt(
				name,
				"Please continue after the size error.",
			);
			expect(result.info.error?.data?.message).toContain(
				"413 Request Entity Too Large",
			);
			// OpenCode can deliver either overflow event first. Only the recovery
			// diagnostic proves the plugin has decided whether to show the hint.
			await until(`${name} recovery rejection diagnostic`, () =>
				log().slice(offset).includes(diagnostic) ? true : undefined,
			);
			await hello();
			hintCounts.push(hintCount());
			handledLog = log();
			diagnosticCounts.push(handledLog.slice(offset).split(diagnostic).length - 1);
			const wire = decisions.filter((row) => row.stage === name);
			expect(wire.at(-1)).toMatchObject({
				kind: "rejected-413",
				hasBlob: false,
			});
			expect(wire.some((row) => row.kind === "summary")).toBe(
				name === "resend-1",
			);
			console.log(
				`[${name}] hints=${hintCount()} diagnostics=${diagnosticCounts.at(-1)} wire=${JSON.stringify(wire)}`,
			);
		}
		expect(hintCounts).toEqual([1, 1, 1, 1]);
		expect(diagnosticCounts).toEqual([1, 1, 1]);
	} finally {
		socket?.close();
		db?.close();
		await host?.kill({ root: "remove" });
		await mock.stop();
	}
}

hostTest(
	"a recovery sent with no older history left does not promise that another resend will help",
	() => scenario(9_000),
	180_000,
);
