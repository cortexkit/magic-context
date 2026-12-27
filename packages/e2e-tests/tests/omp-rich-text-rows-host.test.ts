import { describe, expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import {
	existsSync,
	mkdirSync,
	mkdtempSync,
	readdirSync,
	readFileSync,
	realpathSync,
	writeFileSync,
} from "node:fs";
import { dirname, join } from "node:path";
import { MockProvider } from "../src/mock-provider/server";
import { PiRpcClient } from "../src/pi-runner/rpc-client";
import { resolvePiPackageJson } from "../src/pi-runner/spawn";
import { readJsonLines } from "../src/json-lines";

// Oh My Pi runs one worker daemon per user, and a host started while an
// earlier test's daemon is still alive attaches to it and gets that test's
// provider configuration. Wait (never signal) until no daemon is left, up to
// two minutes; the daemon exits by itself once its hosts are gone.
async function waitForNoOmpDaemon(): Promise<void> {
	const alive = () =>
		readdirSync("/proc").some((entry) => {
			if (!/^\d+$/.test(entry)) return false;
			try {
				return readFileSync(`/proc/${entry}/cmdline`, "utf8").includes(
					"__omp_worker_daemon",
				);
			} catch {
				return false;
			}
		});
	const started = Date.now();
	while (alive() && Date.now() - started < 120_000) await Bun.sleep(500);
	if (Date.now() - started > 1_000)
		console.info(
			`waited ${Date.now() - started} ms for an earlier Oh My Pi daemon to exit`,
		);
}

// Real Oh My Pi through the RPC harness, Codex Responses over the repo mock,
// with WebSockets off (every request full) and on (requests continue a stored
// response). From 19.4.2 a prompt that parses into an atom (an issue mention, a
// model mention) is stored with `richText`, and the host builds its row from
// that field. Magic Context's tag must reach the wire for such a message, the
// text of a dropped one must be sent as its placeholder alone (an image
// attached to it would stay until the old-image lane removes it; these prompts
// carry none), and a continued request that carries the row must be accepted.
// On 18.2.6 the same prompts carry no rich text and the same checks hold.

const hostVersion = JSON.parse(
	readFileSync(resolvePiPackageJson("omp"), "utf8"),
).version as string;
const richHost = existsSync(
	join(dirname(resolvePiPackageJson("omp")), "src/atoms/format.ts"),
);
const usage = { input_tokens: 100, output_tokens: 8 };
const png =
	"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

type Body = { input?: unknown[]; previous_response_id?: string | null };
const userTexts = (body: Body) =>
	(Array.isArray(body.input) ? body.input : [])
		.filter((row) => (row as { role?: string }).role === "user")
		.map((row) => {
			const content = (row as { content?: unknown }).content;
			return Array.isArray(content)
				? content.map((part) => (part as { text?: string }).text ?? "").join("")
				: String(content ?? "");
		});

async function withHost(
	name: string,
	ws: boolean,
	run: (host: {
		rpc: PiRpcClient;
		mock: MockProvider;
		turn: (message: string) => Promise<void>;
		holdNextRead: (stage?: "call" | "result") => {
			ready: Promise<void>;
			release: () => void;
		};
		contexts: () => {
			role?: string;
			content?: unknown;
			richText?: unknown;
			steering?: boolean;
		}[][];
	}) => Promise<void>,
	stableImageTurn = false,
): Promise<{
	received: Body[];
	refusals: string[];
	proposedImageIds: string[];
}> {
	// Every stored rich message of these runs has content equal to its list's
	// rendering, so the plugin may delete the field: no mismatch line is logged.
	const base = join(
		realpathSync(process.env.TMPDIR ?? "/tmp"),
		"magic-context",
		"omp-rich-text-rows-host",
	);
	mkdirSync(base, { recursive: true });
	const root = mkdtempSync(join(base, `${name}-`));
	for (let dir = root; dir !== dirname(dir); dir = dirname(dir))
		expect(existsSync(join(dir, ".git"))).toBe(false);
	const previousLog = process.env.MAGIC_CONTEXT_LOG_PATH;
	const log = join(root, "magic-context.log");
	process.env.MAGIC_CONTEXT_LOG_PATH = log;
	const contextLog = join(root, "context.jsonl");
	const imageChainLog = join(root, "image-chain.jsonl");
	const hold = join(root, "hold");
	const ready = join(root, "ready");
	const release = join(root, "release");
	const recorder = join(root, "recorder.ts");
	// Loaded before Magic Context: records what the host hands over and can hold
	// a read tool result open so a steer arrives mid-turn.
	writeFileSync(
		recorder,
		`import { appendFileSync, existsSync, readFileSync, writeFileSync } from 'node:fs';
export default function(pi) {
  ${
		stableImageTurn
			? `
  // The host normally updates the leading developer row across turns. Use
  // one prompt so the image turn extends the previous request's prefix.
  pi.on('before_agent_start', () => ({ systemPrompt: 'Reply with a short acknowledgement.' }));
  pi.on('before_provider_request', ({ payload }) => {
    if (payload?.previous_response_id && JSON.stringify(payload.input).includes('RT_IMAGE look'))
      appendFileSync(${JSON.stringify(imageChainLog)}, JSON.stringify(payload.previous_response_id) + '\\n');
  });`
			: ""
	}
  pi.on('context', (event) => { appendFileSync(${JSON.stringify(contextLog)}, JSON.stringify(event.messages) + '\\n'); });
  const wait = async (stage) => {
    if (!existsSync(${JSON.stringify(hold)}) || readFileSync(${JSON.stringify(hold)}, 'utf8') !== stage) return;
    writeFileSync(${JSON.stringify(ready)}, 'ready');
    for (let i = 0; i < 600 && !existsSync(${JSON.stringify(release)}); i++) await new Promise((r) => setTimeout(r, 50));
  };
  pi.on('tool_call', async (event) => { if (event.toolName === 'read') await wait('call'); });
  pi.on('tool_result', async (event) => { if (event.toolName === 'read') await wait('result'); });
}
`,
	);
	const mock = new MockProvider();
	const { baseURL } = await mock.start();
	// The model starts each reply with its number, the one after the newest it
	// was shown. A reply without it goes back with the number added; the host
	// then sees another reply than the provider's and sends the whole history
	// instead of continuing the response.
	mock.setDefault((body) => {
		const shown = userTexts(body as Body)
			.join("\n")
			.matchAll(/§(\d+)§ /g);
		const newest = Math.max(0, ...[...shown].map((match) => Number(match[1])));
		return { text: `§${newest + 1}§ RT_DONE`, usage };
	});
	// Codex over WebSockets: forwards the repo mock's events; never rewrites frames.
	const bridge = Bun.serve({
		hostname: "127.0.0.1",
		port: 0,
		async fetch(req, server) {
			if (
				req.headers.get("upgrade")?.toLowerCase() === "websocket" &&
				server.upgrade(req)
			)
				return;
			return fetch(`${baseURL}/responses`, {
				method: req.method,
				headers: { "content-type": "application/json" },
				body: req.method === "POST" ? await req.text() : undefined,
			});
		},
		websocket: {
			async message(socket, frame) {
				const reply = await fetch(`${baseURL}/responses`, {
					method: "POST",
					headers: { "content-type": "application/json" },
					body: String(frame),
				});
				for (const line of (await reply.text()).split("\n"))
					if (line.startsWith("data: ") && line !== "data: [DONE]")
						socket.send(line.slice(6));
			},
		},
	});
	const tmp = process.env.TMPDIR;
	process.env.TMPDIR = root;
	const rpc = new PiRpcClient({
		host: "omp",
		ompMockApi: "openai-codex-responses",
		mockProviderURL: `http://127.0.0.1:${bridge.port}`,
		extensionsBeforeMagicContext: [recorder],
		piSettingsExtra: { providers: { openaiWebsockets: ws ? "on" : "off" } },
		magicContextConfig: {
			auto_update: false,
			memory: { enabled: false },
			compressor: { enabled: false },
			dreamer: { disable: true },
		},
	});
	try {
		await waitForNoOmpDaemon();
		await rpc.start();
		const isolated = () => {
			const files = [
				...new Set(
					execFileSync("lsof", ["-p", String(rpc.pid), "-Fn"], {
						encoding: "utf8",
						stdio: ["ignore", "pipe", "ignore"],
					})
						.split("\n")
						.filter((line) => /^n\/.*\.db(?:-wal|-shm)?$/u.test(line))
						.map((line) => line.slice(1)),
				),
			];
			expect(files.every((file) => file.startsWith(`${root}/`))).toBe(true);
			console.info(`lsof -p ${rpc.pid}: ${JSON.stringify(files)}`);
		};
		isolated();
		const turn = async (message: string) => {
			const end = rpc.waitForEvent((event) => event.type === "agent_end", {
				timeoutMs: 60_000,
			});
			expect((await rpc.sendCommand("prompt", { message })).success).toBe(true);
			await end;
		};
		const holdNextRead = (stage: "call" | "result" = "result") => {
			writeFileSync(hold, stage);
			const waitReady = (async () => {
				for (let i = 0; i < 600 && !existsSync(ready); i++) await Bun.sleep(50);
				if (!existsSync(ready)) throw new Error("the held read never ran");
			})();
			return { ready: waitReady, release: () => writeFileSync(release, "go") };
		};
		const contexts = () =>
			existsSync(contextLog)
				? readJsonLines(contextLog)
				: [];
		await run({ rpc, mock, turn, holdNextRead, contexts });
		isolated();
	} finally {
		await rpc.shutdown();
		// Oh My Pi 19.x can leave a worker daemon; end only processes whose
		// environment points into this test's own root.
		for (const pid of readdirSync("/proc").filter((entry) =>
			/^\d+$/.test(entry),
		)) {
			try {
				const environ = readFileSync(`/proc/${pid}/environ`, "utf8");
				if (
					environ
						.split("\0")
						.some(
							(line) =>
								line.startsWith("MAGIC_CONTEXT_STORAGE_DIR=") &&
								line.includes(root),
						)
				)
					process.kill(Number(pid), "SIGKILL");
			} catch {}
		}
		bridge.stop(true);
		await mock.stop();
		process.env.TMPDIR = tmp;
		if (previousLog === undefined) delete process.env.MAGIC_CONTEXT_LOG_PATH;
		else process.env.MAGIC_CONTEXT_LOG_PATH = previousLog;
	}
	const logs = existsSync(log) ? readFileSync(log, "utf8") : "";
	return {
		received: mock.requests().map((request) => request.body as Body),
		proposedImageIds: existsSync(imageChainLog)
			? readJsonLines(imageChainLog)
			: [],
		refusals: logs
			.split("\n")
			.filter(
				(line) =>
					line.includes("CONTEXT REFUSED") ||
					line.includes("differed from the list's rendering"),
			),
	};
}

/** Lets the agent drop the message carrying `marker` and flushes. */
async function dropMessage(
	host: Parameters<Parameters<typeof withHost>[2]>[0],
	marker: string,
): Promise<string> {
	const latest = host.contexts().at(-1) ?? [];
	const message = latest.find(
		(entry) =>
			entry.role === "user" && JSON.stringify(entry.content).includes(marker),
	);
	expect(message).toBeDefined();
	// The tag Magic Context gave the message, read from the pass's output on the wire.
	const wire = host.mock
		.requests()
		.map((request) => userTexts(request.body as Body).join("\n"))
		.join("\n");
	const tag = new RegExp(`§(\\d+)§ (?:<!-- [^>]+ -->\\n)?${marker}`).exec(
		wire,
	)?.[1];
	if (tag === undefined)
		throw new Error(
			`no tag in front of ${marker} on the wire; user rows sent: ${JSON.stringify(wire.slice(-1500))}`,
		);
	host.mock.script([
		{
			usage,
			openaiOutput: [
				{
					type: "function_call",
					id: "fc_drop",
					call_id: "call_drop",
					name: "ctx_reduce",
					arguments: JSON.stringify({ drop: tag }),
				},
			],
		},
		{ text: "RT_QUEUED", usage },
	]);
	await host.turn("RT_DROP_IT");
	await host.rpc.sendCommand("prompt", { message: "/ctx-flush" });
	await Bun.sleep(1500);
	return tag as string;
}

// Magic Context refuses Codex WebSocket follow-ups on Oh My Pi 18 by design, so
// the continued-request variant runs from 19 on.
const websocketModes =
	Number(hostVersion.split(".")[0]) >= 19 ? [false, true] : [false];
for (const ws of websocketModes) {
	const mode = ws ? "WebSockets on" : "WebSockets off";
	describe(`OMP ${hostVersion} rich-text user rows, ${mode}`, () => {
		test("a mention prompt is sent tagged, then as its placeholder alone after a drop", async () => {
			const RICH = "RT_RICH_A see issue://42 RT_RICH_B";
			let tag = "";
			let rich: { richText?: unknown } | undefined;
			const { received, refusals } = await withHost(
				`mention-${ws}`,
				ws,
				async (host) => {
					for (const text of ["RT_FIRST", "RT_SECOND", "RT_THIRD"])
						await host.turn(text);
					await host.turn(RICH);
					rich = host
						.contexts()
						.at(-1)
						?.find((entry) =>
							JSON.stringify(entry.content).includes("RT_RICH_A"),
						);
					await host.turn("RT_AFTER_RICH");
					tag = await dropMessage(host, "RT_RICH_A");
					await host.turn("RT_AFTER_DROP");
					await host.turn("RT_AFTER_DROP_TWO");
				},
			);
			expect(rich?.richText !== undefined).toBe(richHost);
			expect(refusals).toEqual([]);
			const texts = received.map(userTexts);
			const sentRich = texts
				.flat()
				.filter((text) => text.includes("RT_RICH_A"));
			expect(sentRich.length).toBeGreaterThan(0);
			expect(sentRich.every((text) => text.startsWith(`§${tag}§ `))).toBe(true);
			const afterDrop = received.findIndex((body) =>
				userTexts(body).some((text) => text.includes("RT_AFTER_DROP")),
			);
			expect(afterDrop).toBeGreaterThan(0);
			for (const body of received.slice(afterDrop))
				expect(JSON.stringify(body.input)).not.toContain("RT_RICH_A");
			const full = received
				.slice(afterDrop)
				.filter((body) => !body.previous_response_id);
			for (const body of full)
				expect(userTexts(body)).toContain(`[dropped §${tag}§]`);
			if (!ws) expect(full.length).toBeGreaterThan(0);
			if (ws && richHost)
				// The row was carried by a continued request and accepted.
				expect(
					received.some(
						(body) =>
							body.previous_response_id &&
							userTexts(body).some((text) => text.includes("RT_RICH_A")),
					),
				).toBe(true);
		}, 240_000);

		test("a steered rich message is sent tagged inside the interjection notice", async () => {
			const STEER = "RT_STEER_A see issue://9 RT_STEER_B";
			const { received, refusals } = await withHost(
				`steer-${ws}`,
				ws,
				async (host) => {
					await host.turn("RT_FIRST");
					host.mock.addMatcher((body) => {
						const input = JSON.stringify((body as Body).input ?? []);
						return input.includes("RT_TOOL_TURN") &&
							!input.includes("function_call_output")
							? {
									usage,
									openaiOutput: [
										{
											type: "function_call",
											id: "fc_read",
											call_id: "call_read",
											name: "read",
											arguments: JSON.stringify({ path: "fixture.txt" }),
										},
									],
								}
							: null;
					});
					writeFileSync(
						join(host.rpc.env.workdir, "fixture.txt"),
						"RT_FIXTURE\n",
					);
					const held = host.holdNextRead();
					const end = host.rpc.waitForEvent(
						(event) => event.type === "agent_end",
						{ timeoutMs: 60_000 },
					);
					expect(
						(await host.rpc.sendCommand("prompt", { message: "RT_TOOL_TURN" }))
							.success,
					).toBe(true);
					await held.ready;
					expect(
						(await host.rpc.sendCommand("steer", { message: STEER })).success,
					).toBe(true);
					held.release();
					await end;
					await host.turn("RT_AFTER_STEER see issue://10");
				},
			);
			expect(refusals).toEqual([]);
			const steered = received
				.flatMap(userTexts)
				.filter((text) => text.includes("RT_STEER_A"));
			expect(steered.length).toBeGreaterThan(0);
			expect(
				steered.every((text) =>
					/<\/system-notice>\n§\d+§ RT_STEER_A/.test(text),
				),
			).toBe(true);
		}, 240_000);

		test("a steered rich message on a tool turn aborted before the tool ran, then the next prompt", async () => {
			const STEER = "RT_ABORT_STEER see issue://11";
			const { received, refusals } = await withHost(
				`abort-${ws}`,
				ws,
				async (host) => {
					await host.turn("RT_FIRST");
					host.mock.addMatcher((body) => {
						const input = JSON.stringify((body as Body).input ?? []);
						return input.includes("RT_TOOL_TURN") &&
							!input.includes("function_call_output")
							? {
									usage,
									openaiOutput: [
										{
											type: "function_call",
											id: "fc_read",
											call_id: "call_read",
											name: "read",
											arguments: JSON.stringify({ path: "fixture.txt" }),
										},
									],
								}
							: null;
					});
					writeFileSync(
						join(host.rpc.env.workdir, "fixture.txt"),
						"RT_FIXTURE\n",
					);
					const held = host.holdNextRead("call");
					const end = host.rpc.waitForEvent(
						(event) => event.type === "agent_end",
						{ timeoutMs: 60_000 },
					);
					expect(
						(await host.rpc.sendCommand("prompt", { message: "RT_TOOL_TURN" }))
							.success,
					).toBe(true);
					await held.ready;
					expect(
						(await host.rpc.sendCommand("steer", { message: STEER })).success,
					).toBe(true);
					expect((await host.rpc.sendCommand("abort", {})).success).toBe(true);
					held.release();
					await end;
					await Bun.sleep(500);
					await host.turn("RT_AFTER_ABORT see issue://12");
					console.info(
						`aborted turn as the host hands it over: ${JSON.stringify(
							(host.contexts().at(-1) ?? []).map((entry) => ({
								role: entry.role,
								steering: entry.steering,
								rich: entry.richText !== undefined,
								text: JSON.stringify(entry.content).slice(0, 80),
							})),
						)}`,
					);
				},
			);
			expect(refusals).toEqual([]);
			const after = received
				.flatMap(userTexts)
				.filter((text) => text.includes("RT_AFTER_ABORT"));
			expect(after.length).toBeGreaterThan(0);
			expect(after.every((text) => /^§\d+§ RT_AFTER_ABORT/.test(text))).toBe(
				true,
			);
		}, 240_000);

		test.if(richHost)(
			"a bound model mention keeps its element, with the tag in front",
			async () => {
				const MDL = "RT_MDL ask ^mock/mock-model please";
				let rich: { richText?: unknown } | undefined;
				let tag = "";
				const { received, refusals } = await withHost(
					`model-${ws}`,
					ws,
					async (host) => {
						for (const text of ["RT_FIRST", "RT_SECOND"]) await host.turn(text);
						await host.turn(MDL);
						rich = host
							.contexts()
							.at(-1)
							?.find((entry) =>
								JSON.stringify(entry.content).includes("RT_MDL"),
							);
						await host.turn("RT_AFTER_MDL");
						tag = await dropMessage(host, "RT_MDL");
						await host.turn("RT_AFTER_DROP");
					},
				);
				// The host renders this atom itself, so the plugin keeps the list.
				expect(JSON.stringify(rich?.richText)).toContain('"agent":"m1"');
				expect(refusals).toEqual([]);
				const sent = received
					.flatMap(userTexts)
					.filter((text) => text.includes("RT_MDL"));
				expect(sent.length).toBeGreaterThan(0);
				expect(
					sent.every((text) =>
						new RegExp(
							`^§${tag}§ RT_MDL ask <MDL id="1" agent="m1" [^>]*/> please$`,
						).test(text),
					),
				).toBe(true);
				if (ws)
					expect(
						received.some(
							(body) =>
								body.previous_response_id &&
								userTexts(body).some((text) => text.includes("<MDL")),
						),
					).toBe(true);
				const afterDrop = received.findIndex((body) =>
					userTexts(body).some((text) => text.includes("RT_AFTER_DROP")),
				);
				for (const body of received.slice(afterDrop))
					expect(JSON.stringify(body.input)).not.toContain("RT_MDL");
			},
			240_000,
		);

		test("an image prompt (no rich text over RPC) is sent tagged", async () => {
			const [major, minor] = hostVersion.split(".").map(Number);
			const convert = ws && (major > 19 || (major === 19 && minor >= 2));
			const { received, refusals, proposedImageIds } = await withHost(
				`image-${ws}`,
				ws,
				async (host) => {
					await host.turn("RT_FIRST");
					const end = host.rpc.waitForEvent(
						(event) => event.type === "agent_end",
						{ timeoutMs: 60_000 },
					);
					expect(
						(
							await host.rpc.sendCommand("prompt", {
								message: "RT_IMAGE look",
								images: [{ type: "image", data: png, mimeType: "image/png" }],
							})
						).success,
					).toBe(true);
					await end;
					await host.turn("RT_AFTER_IMAGE");
				},
				convert,
			);
			expect(refusals).toEqual([]);
			const rows = received
				.flatMap(userTexts)
				.filter((text) => text.includes("RT_IMAGE"));
			expect(rows.length).toBeGreaterThan(0);
			expect(rows.every((text) => /^§\d+§ RT_IMAGE look/.test(text))).toBe(
				true,
			);
			if (convert) {
				expect(proposedImageIds).toHaveLength(1);
				const turns = received.filter((body) =>
					userTexts(body).some((text) =>
						/RT_FIRST|RT_IMAGE|RT_AFTER_IMAGE/.test(text),
					),
				);
				expect(turns).toHaveLength(3);
				const [first, image, after] = turns;
				expect(image.previous_response_id).toBeUndefined();
				expect(image.input?.[0]).toEqual(first.input?.[0]);
				expect(userTexts(image).some((text) => text.includes("RT_FIRST"))).toBe(
					true,
				);
				expect(
					userTexts(image).find((text) => text.includes("RT_IMAGE look")),
				).toContain('<image path="local://');
				expect(after.previous_response_id).toBeTruthy();
				expect(after.previous_response_id).not.toBe(proposedImageIds[0]);
				expect(userTexts(after)).toEqual([
					expect.stringMatching(/^§\d+§ RT_AFTER_IMAGE$/),
				]);
			}
		}, 240_000);
	});
}
