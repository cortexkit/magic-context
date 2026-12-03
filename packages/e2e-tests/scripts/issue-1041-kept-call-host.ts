#!/usr/bin/env bun
import { Database } from "bun:sqlite";
/**
 * Issue 1041 on a real Pi 1.7.0 host, on demand (no CI lane).
 *
 * The fault: a dropped tool call that Magic Context keeps in the request was
 * sent with a `{"dropped": …}` marker in place of its arguments. Pi 1.7.0
 * refuses such a request before sending it when the tool takes a string input
 * (its codemode tool): "Grammar tool call "codemode" requires argument "code"
 * to be a string." A session that dropped codemode calls on OpenAI Codex and
 * then moved to a model that keeps tool pairs beside their reasoning (Pi's
 * router, Azure OpenAI Responses) was refused on every request.
 *
 * What it shows, for the plugin under test:
 *   reported  The session drops 12 codemode calls on Codex (removed there),
 *             then sends on the router and on Azure OpenAI Responses: the
 *             requests are accepted, each kept call carries its arguments,
 *             and back on Codex the calls are removed again.
 *   stuck     A session the published 0.49.93 left refused on the router is
 *             accepted on its very next request with the plugin under test,
 *             and on the requests after it.
 *   flush     A session that lives on the router (no model change) queues
 *             drops of 12 codemode calls with ctx_reduce and applies them with
 *             /ctx-flush. Every request after the flush, a host restart
 *             included, is accepted with the 12 calls carrying their
 *             arguments; so are Azure OpenAI Responses and Codex after it.
 *   flush-stuck
 *             The published 0.49.97 runs the same flush and is refused on the
 *             router (calls beside reasoning sent with the marker); the plugin
 *             under test takes over the same session and its very next
 *             request is accepted, as are the requests after it.
 * The process exits 0 only when every check passes; otherwise it prints the
 * failed checks and exits 1. Against the published 0.49.93 itself the first
 * two scenarios fail, and against 0.49.97 the flush scenarios fail: that is
 * the fault.
 *
 * What it needs: network access (it installs @earendil-works/pi-coding-agent
 * 1.7.0 and @cortexkit/pi-magic-context 0.49.93 and 0.49.97 from npm), Bun,
 * Node, npm, and lsof (fetched from the Debian package scripts/gate-tools.ts
 * pins as LSOF_DEB when it is missing).
 *
 * Usage, from the repository root:
 *   bun packages/e2e-tests/scripts/issue-1041-kept-call-host.ts \
 *     --plugin=checkout|published|<path to a packed .tgz> \
 *     [--scenario=reported|stuck|flush|flush-stuck|all] [--out=<report.json>]
 * `published` runs the scenarios with 0.49.93 (reported, stuck) or 0.49.97
 * (flush, flush-stuck) as the plugin under test.
 * `checkout` builds and packs packages/pi-plugin from this checkout.
 *
 * Live stores are never touched: every host process runs with HOME, the XDG
 * directories, PI_CODING_AGENT_DIR, OPENCODE_DB and MAGIC_CONTEXT_STORAGE_DIR
 * inside one throwaway root ($TMPDIR/magic-context/issue-1041-kept-call/...).
 * The script prints the database files `lsof -p <pid>` shows for each host
 * process and fails if any lies outside that root.
 */
import {
	existsSync,
	mkdirSync,
	mkdtempSync,
	readFileSync,
	writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { zstdDecompressSync } from "node:zlib";
import { LSOF_DEB, verifyDownload } from "../../../scripts/gate-tools";
import { MockProvider } from "../src/mock-provider/server";

const PI_VERSION = "1.7.0";
const PUBLISHED_PLUGIN = "0.49.93";
// The release whose /ctx-flush left calls beside reasoning with the marker.
const FLUSH_PUBLISHED_PLUGIN = "0.49.97";
const FLUSH_SCENARIOS = new Set(["flush", "flush-stuck"]);
const REPO_ROOT = resolve(import.meta.dir, "../../..");
const GRAMMAR_REFUSAL =
	'Grammar tool call "codemode" requires argument "code" to be a string.';

const args = new Map(
	process.argv.slice(2).map((arg) => {
		const [key, ...value] = arg.replace(/^--/, "").split("=");
		return [key, value.join("=")] as const;
	}),
);
const pluginArg = args.get("plugin") ?? "checkout";
const scenarios =
	(args.get("scenario") ?? "all") === "all"
		? ["reported", "stuck", "flush", "flush-stuck"]
		: [args.get("scenario") as string];

const runBase = join(tmpdir(), "magic-context/issue-1041-kept-call");
mkdirSync(runBase, { recursive: true });
const runRoot = mkdtempSync(join(runBase, "run-"));
const report: Record<string, unknown>[] = [];
const failures: string[] = [];
const note = (row: Record<string, unknown>) => {
	report.push(row);
	console.log(JSON.stringify(row));
};
const check = (name: string, ok: boolean, detail: unknown) => {
	note({ check: name, ok, detail });
	if (!ok) failures.push(name);
};

function run(cmd: string[], cwd: string, label: string) {
	const result = Bun.spawnSync(cmd, { cwd, stdout: "pipe", stderr: "pipe" });
	if (result.exitCode !== 0)
		throw new Error(
			`${label} failed (${result.exitCode}): ${result.stderr.toString().slice(-2000)}`,
		);
	return result.stdout.toString();
}

/** Install Pi and a plugin package into their own directory under the run root. */
function install(dir: string, plugin: string) {
	mkdirSync(dir, { recursive: true });
	writeFileSync(join(dir, "package.json"), '{"name":"host","private":true}');
	run(
		[
			"npm",
			"install",
			"--no-audit",
			"--no-fund",
			"--loglevel=error",
			`@earendil-works/pi-coding-agent@${PI_VERSION}`,
			plugin,
		],
		dir,
		`npm install ${plugin}`,
	);
	return dir;
}

function pluginUnderTest(): string {
	if (pluginArg === "published")
		return `published ${PUBLISHED_PLUGIN} or ${FLUSH_PUBLISHED_PLUGIN}, per scenario`;
	if (pluginArg !== "checkout") return resolve(pluginArg);
	const pkg = join(REPO_ROOT, "packages/pi-plugin");
	run(["bun", "run", "build"], pkg, "build packages/pi-plugin");
	const name = run(
		["npm", "pack", "--silent", "--pack-destination", runRoot],
		pkg,
		"npm pack",
	)
		.trim()
		.split("\n")
		.at(-1) as string;
	return join(runRoot, name);
}

async function ensureLsof(dir: string): Promise<void> {
	if (Bun.which("lsof")) return;
	const response = await fetch(LSOF_DEB.url, {
		signal: AbortSignal.timeout(15_000),
	});
	if (!response.ok) throw new Error(`lsof download: HTTP ${response.status}`);
	const bytes = new Uint8Array(await response.arrayBuffer());
	verifyDownload(bytes, LSOF_DEB.sha256);
	const target = join(dir, "pinned-lsof");
	mkdirSync(target, { recursive: true });
	writeFileSync(join(target, "lsof.deb"), bytes);
	run(["dpkg-deb", "-x", join(target, "lsof.deb"), target], target, "dpkg-deb");
	process.env.PATH = `${join(target, "usr/bin")}:${process.env.PATH ?? ""}`;
}

const piCliIn = (dir: string) => {
	const manifestPath = join(
		dir,
		"node_modules/@earendil-works/pi-coding-agent/package.json",
	);
	const manifest = JSON.parse(readFileSync(manifestPath, "utf8"));
	const bin = typeof manifest.bin === "string" ? manifest.bin : manifest.bin.pi;
	return {
		version: manifest.version as string,
		cli: join(dir, "node_modules/@earendil-works/pi-coding-agent", bin),
	};
};
const pluginEntryIn = (dir: string) =>
	join(dir, "node_modules/@cortexkit/pi-magic-context/dist/index.js");

// ---------------------------------------------------------------------------
// One scenario: its own throwaway home, a mock provider, and a Pi session file
// with 15 codemode calls on OpenAI Codex, each beside its reasoning.

async function scenarioRun(
	name: string,
	hosts: { old: string; underTest: string },
) {
	const root = mkdtempSync(join(runRoot, `${name}-`));
	const env: Record<string, string> = {
		PATH: process.env.PATH ?? "",
		HOME: root,
		PI_CODING_AGENT_DIR: join(root, "agent"),
		PI_OFFLINE: "1",
		PI_SKIP_VERSION_CHECK: "1",
		MAGIC_CONTEXT_LOG_SYNC: "1",
		TMPDIR: root,
		OPENCODE_DB: join(root, "opencode.db"),
	};
	for (const key of [
		"XDG_DATA_HOME",
		"XDG_CONFIG_HOME",
		"XDG_STATE_HOME",
		"XDG_RUNTIME_DIR",
		"XDG_CACHE_HOME",
		"MAGIC_CONTEXT_STORAGE_DIR",
	]) {
		env[key] = join(root, key);
		mkdirSync(env[key], { recursive: true });
	}
	mkdirSync(env.PI_CODING_AGENT_DIR, { recursive: true });
	mkdirSync(join(env.XDG_CONFIG_HOME, "cortexkit"), { recursive: true });
	mkdirSync(join(root, "project"), { recursive: true });
	writeFileSync(
		join(env.XDG_CONFIG_HOME, "cortexkit/magic-context.jsonc"),
		JSON.stringify({
			enabled: true,
			protected_tokens: 4000,
			memory: { enabled: false, git_commit_indexing: { enabled: false } },
			embedding: { provider: "off" },
			dreamer: { disable: true },
			historian: { disable: true },
		}),
	);
	writeFileSync(
		join(env.PI_CODING_AGENT_DIR, "settings.json"),
		JSON.stringify({
			compaction: { enabled: false },
			retry: { enabled: false },
			enableInstallTelemetry: false,
			transport: "sse",
			defaultTools: ["+codemode"],
		}),
	);

	const mock = new MockProvider();
	const { baseURL } = await mock.start({
		thinkingScope: () => `issue-1041-${name}`,
	});
	const MOCK_INPUT_TOKENS = 45_000;
	mock.setDefault({
		text: "OK",
		usage: { input_tokens: MOCK_INPUT_TOKENS, output_tokens: 5 },
	});
	// Pi's OpenAI Codex and Azure providers post zstd bodies to <base>/responses
	// and <base>/openai/v1/responses; the mock reads plain JSON at /responses.
	const relay = Bun.serve({
		hostname: "127.0.0.1",
		port: 0,
		async fetch(request) {
			const headers = new Headers(request.headers);
			headers.delete("host");
			headers.delete("content-length");
			let body = new Uint8Array(await request.arrayBuffer());
			if (headers.get("content-encoding") === "zstd") {
				body = new Uint8Array(zstdDecompressSync(body));
				headers.delete("content-encoding");
			}
			return fetch(`${baseURL}/responses`, {
				method: request.method,
				headers,
				body: body.buffer as ArrayBuffer,
			});
		},
	});
	const jwt = `eyJhbGciOiJub25lIn0.${Buffer.from(
		JSON.stringify({
			"https://api.openai.com/auth": { chatgpt_account_id: "fake-1041" },
		}),
	).toString("base64url")}.placeholder`;
	const responsesModel = (id: string) => ({
		id,
		name: id,
		reasoning: true,
		input: ["text"],
		contextWindow: 200_000,
		maxTokens: 8192,
		compat: { supportsOpenAIGrammarTools: true },
		cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
	});
	writeFileSync(
		join(env.PI_CODING_AGENT_DIR, "models.json"),
		JSON.stringify({
			providers: {
				"openai-codex": {
					api: "openai-codex-responses",
					apiKey: jwt,
					baseUrl: `http://127.0.0.1:${relay.port}`,
					models: [
						responsesModel("issue-1041-astra"),
						responsesModel("issue-1041-sol"),
					],
				},
				"mock-azure": {
					api: "azure-openai-responses",
					apiKey: "local-mock-key",
					baseUrl: `http://127.0.0.1:${relay.port}/openai/v1`,
					models: [responsesModel("issue-1041-azure")],
				},
			},
		}),
	);
	// The router model, and an observer of the codemode calls each request
	// carries (real arguments or markers) as the context event leaves Pi.
	const shapesPath = join(root, "shapes.jsonl");
	const extension = join(root, "issue-1041-fixture.mjs");
	writeFileSync(
		extension,
		`import { appendFileSync } from "node:fs";
export default (pi) => {
	pi.registerVirtualModel({
		provider: "router",
		id: "auto",
		name: "Auto",
		thinkingLevels: ["high"],
		contextWindow: 200000,
		maxTokens: 8192,
		route(_request, ctx) {
			return { model: ctx.modelRegistry.find("openai-codex", "issue-1041-sol"), thinkingLevel: "high" };
		},
	});
	pi.on("context", (event, ctx) => {
		const calls = event.messages.flatMap((m) =>
			m.role === "assistant" && Array.isArray(m.content)
				? m.content.filter((p) => p.type === "toolCall" && p.name === "codemode")
				: [],
		);
		appendFileSync(${JSON.stringify(shapesPath)}, JSON.stringify({
			model: ctx.model && \`\${ctx.model.provider}/\${ctx.model.id}\`,
			code: calls.filter((c) => typeof c.arguments?.code === "string").length,
			markers: calls.filter((c) => typeof c.arguments?.dropped === "string").length,
		}) + "\\n");
	});
};
`,
	);

	// The session file: 15 codemode calls (the 12 oldest large), filler turns,
	// and 12 read calls.
	const sessionId = "00000000-1041-4000-8000-00000000c0de";
	const sessionFile = join(root, "session.jsonl");
	const entries: Record<string, unknown>[] = [
		{
			type: "session",
			version: 3,
			id: sessionId,
			timestamp: new Date(Date.now() - 3_600_000).toISOString(),
			cwd: join(root, "project"),
		},
	];
	let parentId: string | null = null;
	const append = (entry: Record<string, unknown>) => {
		const id = `e${entries.length.toString(16).padStart(7, "0")}`;
		const timestamp = Date.now() - 3_000_000 + entries.length * 1000;
		entries.push({
			...entry,
			id,
			parentId,
			timestamp: new Date(timestamp).toISOString(),
		});
		parentId = id;
	};
	const message = (body: Record<string, unknown>) =>
		append({
			type: "message",
			message: {
				...body,
				timestamp: Date.now() - 3_000_000 + entries.length * 1000,
			},
		});
	append({
		type: "model_change",
		provider: "openai-codex",
		modelId: "issue-1041-astra",
	});
	const text = (value: string) => ({ type: "text", text: value });
	const assistant = {
		role: "assistant",
		api: "openai-codex-responses",
		provider: "openai-codex",
		model: "issue-1041-astra",
		usage: {
			input: 1200,
			output: 5,
			cacheRead: 0,
			cacheWrite: 0,
			totalTokens: 1205,
			cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
		},
	};
	const script = (n: number) =>
		n >= 12
			? `// step ${n}\nconst kept = ${n};`
			: [
					`// step ${n}`,
					...Array.from(
						{ length: 40 },
						(_, line) =>
							`const value${line} = await tools.read({ path: "src/file-${n}-${line}.ts" });`,
					),
				].join("\n");
	message({ role: "user", content: [text("Start session.")] });
	message({ ...assistant, stopReason: "stop", content: [text("Ready.")] });
	for (let n = 0; n < 15; n++) {
		message({ role: "user", content: [text(`Step ${n}`)] });
		const callId = `call_1041_${n}|ctc_1041_${n}`;
		message({
			...assistant,
			stopReason: "toolUse",
			content: [
				{
					type: "thinking",
					thinking: `Plan ${n}`,
					thinkingSignature: JSON.stringify({
						type: "reasoning",
						id: `rs_${n}`,
						summary: [{ type: "summary_text", text: `Plan ${n}` }],
						encrypted_content: `enc-${n}`,
					}),
				},
				{
					type: "toolCall",
					id: callId,
					name: "codemode",
					arguments: { code: script(n) },
				},
			],
		});
		message({
			role: "toolResult",
			toolCallId: callId,
			toolName: "codemode",
			content: [text(`result ${n}`)],
			isError: false,
		});
		message({ ...assistant, stopReason: "stop", content: [text(`Done ${n}`)] });
	}
	for (let n = 0; n < 12; n++) {
		message({
			role: "user",
			content: [text(`Filler ${n} ${"word ".repeat(20)}`)],
		});
		message({
			...assistant,
			stopReason: "stop",
			content: [text(`Answer ${n} ${"ok ".repeat(60)}`)],
		});
	}
	for (let n = 0; n < 12; n++) {
		const callId = `call_read_${n}|fc_read_${n}`;
		message({ role: "user", content: [text(`Read ${n}`)] });
		message({
			...assistant,
			stopReason: "toolUse",
			content: [
				{
					type: "toolCall",
					id: callId,
					name: "read",
					arguments: { path: `docs/notes-${n}.md` },
				},
			],
		});
		message({
			role: "toolResult",
			toolCallId: callId,
			toolName: "read",
			content: [text(`notes ${n} ${"lorem ipsum ".repeat(120)}`)],
			isError: false,
		});
		message({ ...assistant, stopReason: "stop", content: [text(`Read ${n}`)] });
	}
	writeFileSync(
		sessionFile,
		`${entries.map((entry) => JSON.stringify(entry)).join("\n")}\n`,
	);

	// Host process control over Pi's RPC mode.
	const dbFile = join(env.MAGIC_CONTEXT_STORAGE_DIR, "context.db");
	let child: ReturnType<typeof Bun.spawn> | undefined;
	/** One JSON line Pi's RPC mode wrote: a response, or an agent event. */
	type RpcEvent = {
		type?: string;
		id?: string;
		success?: boolean;
		messages?: Array<{ role?: string; errorMessage?: string }>;
	};
	let events: RpcEvent[] = [];
	let stderr = "";
	let rpcId = 0;
	const waitFor = async <T>(
		predicate: () => T | undefined | false,
		label: string,
		ms = 30_000,
	): Promise<T> => {
		const deadline = Date.now() + ms;
		while (Date.now() < deadline) {
			const found = predicate();
			if (found) return found;
			if (child?.exitCode != null) break;
			await Bun.sleep(20);
		}
		throw new Error(`${label} timed out; stderr=${stderr.slice(-2000)}`);
	};
	const start = (which: "old" | "underTest", model?: [string, string]) => {
		events = [];
		stderr = "";
		const dir = which === "old" ? hosts.old : hosts.underTest;
		const argv = [
			"node",
			piCliIn(dir).cli,
			"--mode",
			"rpc",
			"--session",
			sessionFile,
			"-e",
			pluginEntryIn(dir),
			"-e",
			extension,
		];
		if (model) argv.push("--provider", model[0], "--model", model[1]);
		const host = Bun.spawn(argv, {
			cwd: join(root, "project"),
			env,
			stdin: "pipe",
			stdout: "pipe",
			stderr: "pipe",
		});
		child = host;
		void (async () => {
			let buffer = "";
			for await (const chunk of host.stdout.pipeThrough(
				new TextDecoderStream(),
			)) {
				buffer += chunk;
				const lines = buffer.split("\n");
				buffer = lines.pop() ?? "";
				for (const line of lines) {
					try {
						events.push(JSON.parse(line));
					} catch {}
				}
			}
		})();
		void (async () => {
			for await (const chunk of host.stderr.pipeThrough(
				new TextDecoderStream(),
			))
				stderr += chunk;
		})();
	};
	const stop = async () => {
		if (!child) return;
		child.kill();
		await child.exited;
		child = undefined;
	};
	const command = async (type: string, rest: Record<string, unknown> = {}) => {
		const id = `c-${++rpcId}`;
		const at = events.length;
		const stdin = child?.stdin as import("bun").FileSink;
		stdin.write(`${JSON.stringify({ id, type, ...rest })}\n`);
		stdin.flush();
		const response = await waitFor(
			() => events.slice(at).find((e) => e.type === "response" && e.id === id),
			type,
		);
		if (response.success !== true)
			throw new Error(`${type} failed: ${JSON.stringify(response)}`);
	};
	const proveStores = async (label: string) => {
		const pid = child?.pid;
		let paths: string[] = [];
		await waitFor(() => {
			const lsof = Bun.spawnSync(["lsof", "-p", String(pid)]);
			if (lsof.exitCode !== 0)
				throw new Error(`lsof failed: ${lsof.stderr.toString()}`);
			paths = [
				...new Set(
					lsof.stdout
						.toString()
						.split("\n")
						.filter((line) => /\.db(-wal|-shm)?$/.test(line))
						.map((line) => line.trim().split(/\s+/).at(-1) ?? ""),
				),
			];
			return paths.length > 0;
		}, `${label} lsof`);
		check(
			`${name}: ${label}: every open database is in the throwaway root`,
			paths.every((path) => path.startsWith(`${root}/`)),
			{ pid, paths },
		);
	};
	const switched = (provider: string, modelId: string) =>
		command("set_model", { provider, modelId });
	/** The codemode calls a Responses request carries: real arguments or markers. */
	const wireCalls = (body: Record<string, unknown>) => {
		let code = 0;
		let markers = 0;
		const input = Array.isArray(body.input)
			? (body.input as Array<{
					name?: string;
					type?: string;
					arguments?: string;
					input?: string;
				}>)
			: [];
		for (const item of input) {
			if (item?.name !== "codemode") continue;
			// A custom call carries the code as its input; Oh My Pi sends an
			// empty input for a marker, so only a non-empty input counts.
			if (item.type === "custom_tool_call") {
				if (typeof item.input === "string" && item.input.length > 0) code++;
				else markers++;
			} else if (item.type === "function_call") {
				const parsed = JSON.parse(item.arguments ?? "{}");
				if (typeof parsed.code === "string") code++;
				else if (typeof parsed.dropped === "string") markers++;
			}
		}
		return { code, markers };
	};
	const mainRequests = () =>
		mock.requests().filter((request) => request.path.endsWith("/responses"));
	const send = async (label: string) => {
		const at = events.length;
		const before = mainRequests().length;
		await command("prompt", { message: label });
		const end = await waitFor(
			() => events.slice(at).find((e) => e.type === "agent_end"),
			label,
			60_000,
		);
		await Bun.sleep(150);
		const sent = mainRequests().length - before;
		const last = (end.messages ?? [])
			.filter((m) => m.role === "assistant")
			.at(-1);
		const request = sent > 0 ? mainRequests().at(-1) : undefined;
		const observed = existsSync(shapesPath)
			? readFileSync(shapesPath, "utf8")
					.trim()
					.split("\n")
					.map((l) => JSON.parse(l))
					.at(-1)
			: null;
		const row = {
			scenario: name,
			step: label,
			requestsSent: sent,
			error: last?.errorMessage ?? null,
			contextEvent: observed,
			wire: request ? { path: request.path, ...wireCalls(request.body) } : null,
		};
		note(row);
		return row;
	};
	/** Drop the 12 oldest codemode calls with ctx_reduce and apply them on a Codex fold. */
	const dropOnCodex = async () => {
		const handle = new Database(dbFile, { readonly: true });
		const tags = (
			handle
				.query(
					"SELECT tag_number AS tag FROM tags WHERE session_id = ? AND type = 'tool' AND tool_name = 'codemode' ORDER BY tag_number",
				)
				.all(sessionId) as { tag: number }[]
		).map((row) => row.tag);
		handle.close();
		const drop = tags.slice(0, 12).join(",");
		mock.script([
			{
				content: [
					{
						type: "tool_use",
						id: "tu_1041",
						name: "ctx_reduce",
						input: { drop },
					},
				],
				stop_reason: "tool_use",
				openaiOutput: [
					{
						type: "function_call",
						call_id: "call_reduce_1041",
						name: "ctx_reduce",
						arguments: JSON.stringify({ drop }),
					},
				],
				usage: { input_tokens: MOCK_INPUT_TOKENS, output_tokens: 5 },
			},
			{
				text: "DROPPED",
				usage: { input_tokens: MOCK_INPUT_TOKENS, output_tokens: 5 },
			},
		]);
		await send("drop the 12 oldest codemode calls");
		await switched("openai-codex", "issue-1041-sol");
		return send("the drops apply on a Codex fold");
	};
	const accepted = (row: Awaited<ReturnType<typeof send>>, code: number) =>
		row.error === null &&
		row.requestsSent >= 1 &&
		row.wire?.code === code &&
		row.wire?.markers === 0;
	/** Accepted on the router itself, with no model change on the way. */
	const acceptedOnRouter = (row: Awaited<ReturnType<typeof send>>) =>
		accepted(row, 15) &&
		(row.contextEvent as { model?: string } | null)?.model === "router/auto";
	/** Log lines of the plugin's conversion on a full prompt rebuild (a model change causes one), which ends the marker on its own. */
	const foldConversions = () => {
		const found = Bun.spawnSync(["grep", "-rh", "HARD fold converted", root]);
		return found.stdout.toString().trim().split("\n").filter(Boolean).length;
	};
	/** The session's tool rows by status and drop mode, and its queued drops. */
	const storedDrops = () => {
		const handle = new Database(dbFile, { readonly: true });
		try {
			return {
				pending: (
					handle
						.query("SELECT COUNT(*) AS n FROM pending_ops WHERE session_id = ?")
						.get(sessionId) as { n: number }
				).n,
				tools: handle
					.query(
						"SELECT status, drop_mode AS mode, COUNT(*) AS n FROM tags WHERE session_id = ? AND type = 'tool' AND tool_name = 'codemode' GROUP BY status, drop_mode ORDER BY status, drop_mode",
					)
					.all(sessionId),
			};
		} finally {
			handle.close();
		}
	};
	/**
	 * On the router (a model that keeps tool pairs beside reasoning): queue
	 * drops of the 12 oldest codemode calls with ctx_reduce, then apply them
	 * with /ctx-flush. No model change before the flush.
	 */
	const flushOnRouter = async (label: string) => {
		await switched("router", "auto");
		const base = await send(`${label}: baseline on the router`);
		check(
			`${name}: baseline on the router is accepted with 15 real calls`,
			accepted(base, 15),
			base,
		);
		await proveStores(label);
		const handle = new Database(dbFile, { readonly: true });
		const tags = (
			handle
				.query(
					"SELECT tag_number AS tag FROM tags WHERE session_id = ? AND type = 'tool' AND tool_name = 'codemode' ORDER BY tag_number",
				)
				.all(sessionId) as { tag: number }[]
		).map((row) => row.tag);
		handle.close();
		const drop = tags.slice(0, 12).join(",");
		mock.script([
			{
				content: [
					{
						type: "tool_use",
						id: "tu_1041",
						name: "ctx_reduce",
						input: { drop },
					},
				],
				stop_reason: "tool_use",
				openaiOutput: [
					{
						type: "function_call",
						call_id: "call_reduce_1041",
						name: "ctx_reduce",
						arguments: JSON.stringify({ drop }),
					},
				],
				usage: { input_tokens: MOCK_INPUT_TOKENS, output_tokens: 5 },
			},
			{
				text: "QUEUED",
				usage: { input_tokens: MOCK_INPUT_TOKENS, output_tokens: 5 },
			},
		]);
		const queued = await send(`${label}: ctx_reduce queues 12 calls`);
		check(
			`${name}: queueing on the router is accepted`,
			queued.error === null,
			queued,
		);
		const quiet = await send(`${label}: router, drops still queued`);
		check(
			`${name}: the router with drops still queued is accepted with 15 real calls`,
			accepted(quiet, 15),
			quiet,
		);
		await command("prompt", { message: "/ctx-flush" });
		await Bun.sleep(1000);
		const flushed = storedDrops();
		note({ scenario: name, step: `${label}: /ctx-flush`, stored: flushed });
		check(
			`${name}: /ctx-flush applied every queued drop`,
			flushed.pending === 0,
			flushed,
		);
	};

	try {
		note({ scenario: name, root, pi: piCliIn(hosts.underTest).version });
		if (name === "reported") {
			start("underTest", ["openai-codex", "issue-1041-astra"]);
			await send("baseline");
			await proveStores("plugin under test");
			const applied = await dropOnCodex();
			check(
				"reported: on Codex the 12 dropped calls are removed",
				accepted(applied, 3),
				applied,
			);
			await switched("router", "auto");
			for (const label of ["router, first send", "router, second send"]) {
				const row = await send(label);
				check(
					`reported: ${label} is accepted with 15 real calls`,
					accepted(row, 15),
					row,
				);
			}
			await switched("mock-azure", "issue-1041-azure");
			for (const label of ["Azure, first send", "Azure, second send"]) {
				const row = await send(label);
				check(
					`reported: ${label} is accepted with 15 real calls`,
					accepted(row, 15),
					row,
				);
			}
			await switched("openai-codex", "issue-1041-sol");
			const back = await send("back on Codex");
			check(
				"reported: back on Codex the dropped calls are removed again",
				accepted(back, 3),
				back,
			);
			await switched("router", "auto");
			const again = await send("router again");
			check(
				"reported: router again is accepted with 15 real calls",
				accepted(again, 15),
				again,
			);
		} else if (name === "flush") {
			start("underTest");
			await flushOnRouter("plugin under test");
			for (const label of [
				"router, the request after /ctx-flush",
				"router, the next request",
			]) {
				const row = await send(label);
				check(
					`flush: ${label} is accepted with 15 real calls`,
					acceptedOnRouter(row),
					row,
				);
			}
			const decided = storedDrops();
			note({
				scenario: name,
				step: "rows after the flush pass",
				stored: decided,
				foldConversionLogLines: foldConversions(),
			});
			check(
				"flush: the flush pass stored each flushed call as kept with its arguments",
				JSON.stringify(decided.tools).includes('"mode":"skeleton_real","n":12'),
				decided,
			);
			await stop();
			start("underTest");
			await proveStores("plugin under test, after a restart");
			const restarted = await send("router after a host restart");
			check(
				"flush: router after a host restart is accepted with 15 real calls",
				acceptedOnRouter(restarted),
				restarted,
			);
			await switched("mock-azure", "issue-1041-azure");
			const azure = await send("Azure after /ctx-flush");
			check(
				"flush: Azure is accepted with 15 real calls",
				accepted(azure, 15),
				azure,
			);
			await switched("openai-codex", "issue-1041-sol");
			const codex = await send("Codex after /ctx-flush");
			check(
				"flush: Codex keeps the 15 calls with their arguments",
				accepted(codex, 15),
				codex,
			);
			await switched("router", "auto");
			const back = await send("router after Codex");
			check(
				"flush: router after Codex is accepted with 15 real calls",
				accepted(back, 15),
				back,
			);
		} else if (name === "flush-stuck") {
			// The published 0.49.97 flushes on the router and is then refused:
			// the flushed calls sit beside reasoning and go out with the marker.
			start("old");
			await flushOnRouter(`published ${FLUSH_PUBLISHED_PLUGIN}`);
			const stuck = await send(
				`${FLUSH_PUBLISHED_PLUGIN} on the router after /ctx-flush`,
			);
			check(
				`flush-stuck: ${FLUSH_PUBLISHED_PLUGIN} is refused on the router after /ctx-flush (the fault)`,
				stuck.error === GRAMMAR_REFUSAL && stuck.requestsSent === 0,
				stuck,
			);
			note({
				scenario: name,
				step: "the store the release leaves",
				stored: storedDrops(),
			});
			await stop();
			start("underTest");
			await proveStores("plugin under test");
			for (const label of [
				"the next request after the upgrade",
				"the request after it",
				"a third request",
			]) {
				const row = await send(label);
				check(
					`flush-stuck: ${label} still refuses the saved marker without sending`,
					row.error === GRAMMAR_REFUSAL && row.requestsSent === 0,
					row,
				);
			}
			await switched("openai-codex", "issue-1041-sol");
			const codex = await send("flush-stuck: switch to Codex for one request");
			check(
				"flush-stuck: Codex removes the 12 dropped calls",
				accepted(codex, 3),
				codex,
			);
			await switched("router", "auto");
			const router = await send("flush-stuck: switch back to the router");
			check(
				"flush-stuck: the router sends all 15 real calls after the switch",
				acceptedOnRouter(router),
				router,
			);
			note({
				scenario: name,
				step: "rows after the upgrade",
				stored: storedDrops(),
				foldConversionLogLines: foldConversions(),
			});
		} else {
			// The published 0.49.93 drops the calls on Codex and is then refused
			// on the router: the stuck session.
			start("old", ["openai-codex", "issue-1041-astra"]);
			await send("baseline");
			await proveStores("published 0.49.93");
			await dropOnCodex();
			await switched("router", "auto");
			const stuck = await send(`${PUBLISHED_PLUGIN} on the router`);
			check(
				`stuck: ${PUBLISHED_PLUGIN} is refused on the router (the fault)`,
				stuck.error === GRAMMAR_REFUSAL && stuck.requestsSent === 0,
				stuck,
			);
			await stop();
			start("underTest");
			await proveStores("plugin under test");
			for (const label of [
				"the next request after the upgrade",
				"the request after it",
				"a third request",
			]) {
				const row = await send(label);
				check(
					`stuck: ${label} is accepted with 15 real calls`,
					accepted(row, 15),
					row,
				);
			}
		}
	} finally {
		await stop();
		await mock.stop();
		relay.stop(true);
	}
}

// ---------------------------------------------------------------------------

try {
	await ensureLsof(runRoot);
	const underTest = pluginUnderTest();
	note({ runRoot, plugin: pluginArg, pluginPackage: underTest });
	const installed = new Map<string, string>();
	const published = (version: string) => {
		let dir = installed.get(version);
		if (!dir) {
			dir = install(
				join(runRoot, `host-published-${version}`),
				`@cortexkit/pi-magic-context@${version}`,
			);
			installed.set(version, dir);
		}
		return dir;
	};
	const tested =
		pluginArg === "published"
			? undefined
			: install(join(runRoot, "host-under-test"), underTest);
	for (const name of scenarios) {
		const old = published(
			FLUSH_SCENARIOS.has(name) ? FLUSH_PUBLISHED_PLUGIN : PUBLISHED_PLUGIN,
		);
		await scenarioRun(name, { old, underTest: tested ?? old });
	}
} catch (error) {
	failures.push(
		`run failed: ${error instanceof Error ? error.message : String(error)}`,
	);
	note({ error: String(error) });
}
const out = args.get("out") || join(runRoot, "report.json");
writeFileSync(out, JSON.stringify({ failures, report }, null, 2));
console.log(
	failures.length === 0
		? `PASS: every check passed (${report.filter((row) => "check" in row).length} checks). Report: ${out}`
		: `FAIL: ${failures.length} check(s) failed:\n  ${failures.join("\n  ")}\nReport: ${out}`,
);
process.exit(failures.length === 0 ? 0 : 1);
