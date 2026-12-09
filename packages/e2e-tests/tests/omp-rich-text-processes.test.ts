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
import {
	PiRpcClient,
	type PiRpcClientOptions,
} from "../src/pi-runner/rpc-client";
import {
	createPiIsolatedEnv,
	resolvePiPackageJson,
} from "../src/pi-runner/spawn";

/*
 * Real Oh My Pi hosts over the repository's Anthropic Messages mock, with a
 * model whose signed thinking Magic Context treats as bound to the bytes in
 * front of it. Every answer carries a signed thinking block with its own
 * signature, so each request body shows which kept reasoning went out.
 *
 * - Two host processes opened on one session. From 19.4.3 a process that
 *   opens a session another live process owns never writes that session's
 *   file: its first write moves its conversation to a sibling session with a
 *   new id (session-manager.ts, `#sessionOwnedElsewhere`, header
 *   `continuationOf`). Magic Context then sees two sessions, and a drop made
 *   in one does not apply in the other. On 18.2.6 both processes share the
 *   session, and the other process sends the drop's placeholder.
 * - A host restart. The first request after it replays the conversation. When
 *   OMP stores rich-text rows, Magic Context 0.50 strips kept reasoning rather
 *   than accepting a partial match to the saved request.
 *
 * Everything runs under a throwaway root; `lsof -p` checks that every store
 * the host holds open is inside it.
 */

const manifest = resolvePiPackageJson("omp");
const hostVersion = JSON.parse(readFileSync(manifest, "utf8"))
	.version as string;
const ownedSessions = (() => {
	const file = join(dirname(manifest), "src/session/session-manager.ts");
	return (
		existsSync(file) && readFileSync(file, "utf8").includes("isOwnedElsewhere")
	);
})();
const richHost = existsSync(join(dirname(manifest), "src/atoms/format.ts"));
const MODEL = { id: "claude-opus-5-5", name: "Mock Opus 5.5" };
const usage = { input_tokens: 100, output_tokens: 8 };
type Body = { messages?: { role: string; content: unknown }[] };

const textOf = (content: unknown): string =>
	typeof content === "string"
		? content
		: Array.isArray(content)
			? content
					.map((part) => {
						const p = part as { type?: string; text?: string };
						return p.type === "text" ? (p.text ?? "") : "";
					})
					.join("")
			: "";
const userTexts = (body: Body | undefined) =>
	(body?.messages ?? [])
		.filter((message) => message.role === "user")
		.map((message) => textOf(message.content));
const keptSignatures = (body: Body | undefined) =>
	(body?.messages ?? []).flatMap((message) =>
		message.role === "assistant" && Array.isArray(message.content)
			? (message.content as { type?: string; signature?: string }[])
					.filter((part) => part.type === "thinking" && part.signature)
					.map((part) => part.signature as string)
			: [],
	);

// Oh My Pi runs one worker daemon per user; a host started while an earlier
// test's daemon is alive attaches to it. Poll (never signal) until none is
// left; the daemon exits by itself once its hosts are gone.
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
	for (let i = 0; i < 240 && alive(); i++) await Bun.sleep(500);
}

interface Session {
	start(
		extra?: Partial<PiRpcClientOptions>,
		wait?: boolean,
	): Promise<PiRpcClient>;
	/** Sends one prompt and returns the request bodies it produced. */
	turn(rpc: PiRpcClient, message: string): Promise<Body[]>;
	queue(responses: unknown[]): void;
	bodies(): Body[];
	logText(): string;
	state(rpc: PiRpcClient): Promise<{ sessionFile: string; sessionId: string }>;
}

async function withSession(name: string, run: (s: Session) => Promise<void>) {
	const base = join(
		realpathSync(process.env.TMPDIR ?? "/tmp"),
		"magic-context",
		"omp-rich-text-processes",
	);
	mkdirSync(base, { recursive: true });
	const root = mkdtempSync(join(base, `${name}-`));
	const previousLog = process.env.MAGIC_CONTEXT_LOG_PATH;
	const logPath = join(root, "magic-context.log");
	process.env.MAGIC_CONTEXT_LOG_PATH = logPath;
	const mock = new MockProvider();
	const { baseURL } = await mock.start();
	const queued: unknown[] = [];
	let answers = 0;
	mock.addMatcher(() => {
		const next = queued.shift();
		if (next) return next as never;
		answers += 1;
		return {
			usage,
			content: [
				{
					type: "thinking",
					thinking: `THINK ${answers}`,
					signature: `SIG${answers}`,
				},
				{ type: "text", text: `RT_DONE ${answers}` },
			],
		} as never;
	});
	const tmp = process.env.TMPDIR;
	process.env.TMPDIR = root;
	const clients: PiRpcClient[] = [];
	const env: PiRpcClientOptions["env"] = createPiIsolatedEnv(undefined, "omp");
	const isolated = (rpc: PiRpcClient) => {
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
		console.info(`lsof -p ${rpc.pid}: ${JSON.stringify(files)}`);
		expect(files.every((file) => file.startsWith(`${root}/`))).toBe(true);
	};
	const s: Session = {
		async start(extra = {}, wait = true) {
			const rpc = new PiRpcClient({
				host: "omp",
				mockProviderURL: baseURL,
				ompMockModels: [MODEL],
				env,
				magicContextConfig: {
					auto_update: false,
					memory: { enabled: false },
					compressor: { enabled: false },
					dreamer: { disable: true },
				},
				...extra,
			} as PiRpcClientOptions);
			clients.push(rpc);
			if (wait) await waitForNoOmpDaemon();
			await rpc.start();
			isolated(rpc);
			return rpc;
		},
		async turn(rpc, message) {
			const from = mock.requests().length;
			const end = rpc.waitForEvent((event) => event.type === "agent_end", {
				timeoutMs: 120_000,
			});
			expect((await rpc.sendCommand("prompt", { message })).success).toBe(true);
			await end;
			return mock
				.requests()
				.slice(from)
				.map((request) => request.body as Body);
		},
		queue(responses) {
			queued.push(...responses);
		},
		bodies: () => mock.requests().map((request) => request.body as Body),
		logText: () => (existsSync(logPath) ? readFileSync(logPath, "utf8") : ""),
		async state(rpc) {
			const state = (await rpc.sendCommand("get_state", {})) as {
				data?: { sessionFile?: string; sessionId?: string };
			};
			return {
				sessionFile: String(state.data?.sessionFile),
				sessionId: String(state.data?.sessionId),
			};
		},
	};
	try {
		await run(s);
	} finally {
		for (const rpc of clients) await rpc.shutdown().catch(() => {});
		await mock.stop();
		process.env.TMPDIR = tmp;
		if (previousLog === undefined) delete process.env.MAGIC_CONTEXT_LOG_PATH;
		else process.env.MAGIC_CONTEXT_LOG_PATH = previousLog;
	}
}

const RICH = "RT_RICH_A see issue://42 RT_RICH_B";

/** The tag number Magic Context gave `marker`'s message in `bodies`. */
function tagOf(bodies: Body[], marker: string): string | undefined {
	for (const body of bodies)
		for (const text of userTexts(body)) {
			const match = new RegExp(`§(\\d+)§ (?:<!-- [^>]+ -->\\n)?${marker}`).exec(
				text,
			);
			if (match) return match[1];
		}
	return undefined;
}

/** The agent drops `tag`, then the person flushes. */
async function dropAndFlush(s: Session, rpc: PiRpcClient, tag: string) {
	s.queue([
		{
			usage,
			stop_reason: "tool_use",
			content: [
				{
					type: "tool_use",
					id: "toolu_drop",
					name: "ctx_reduce",
					input: { drop: tag },
				},
			],
		},
		{ usage, content: [{ type: "text", text: "RT_QUEUED" }] },
	]);
	await s.turn(rpc, "RT_DROP_IT");
	await rpc.sendCommand("prompt", { message: "/ctx-flush" });
	for (let i = 0; i < 100 && !s.logText().includes("flush"); i++)
		await Bun.sleep(100);
}

/** Session ids that the plugin's log names, in order of first appearance. */
const loggedSessions = (log: string) => [
	...new Set(
		[...log.matchAll(/\[magic-context\]\[([0-9a-f]{8}-[0-9a-f-]{27})\]/g)].map(
			(match) => match[1] as string,
		),
	),
];

describe(`OMP ${hostVersion}: rich-text rows across processes`, () => {
	test(ownedSessions
		? "a second process opened on a session another live process owns continues in its own copy; a drop there does not apply to the first"
		: "two processes open on one session share it; the other process sends the drop's placeholder", async () => {
		await withSession("two", async (s) => {
			const one = await s.start();
			for (const text of ["RT_FIRST", RICH, "RT_SECOND"])
				await s.turn(one, text);
			const first = await s.state(one);
			const two = await s.start(
				{ hostArgs: ["--session", first.sessionFile] },
				false,
			);
			await s.turn(two, "RT_TWO_FIRST");
			const second = await s.state(two);
			await s.turn(one, "RT_ONE_AGAIN");
			const tag = tagOf(s.bodies(), "RT_RICH_A");
			expect(tag).toBeDefined();
			await dropAndFlush(s, two, tag as string);
			const twoAfter = await s.turn(two, "RT_TWO_AFTER_DROP");
			const oneAfter = await s.turn(one, "RT_ONE_AFTER_OTHER_DROP");
			const placeholder = `[dropped §${tag}§]`;
			expect(userTexts(twoAfter.at(-1))).toContain(placeholder);
			const sessions = loggedSessions(s.logText());
			const sibling = readFileSync(second.sessionFile, "utf8").split("\n");
			const header = sibling
				.map((line) => {
					try {
						return JSON.parse(line) as Record<string, unknown>;
					} catch {
						return undefined;
					}
				})
				.find((entry) => entry?.type === "session");
			// What the second process's own copy starts with, for the record.
			console.info(
				`two processes: first=${JSON.stringify(first)} second=${JSON.stringify(second)} logged=${JSON.stringify(sessions)} siblingHeader=${JSON.stringify(header)?.slice(0, 400)} cloneLines=${JSON.stringify(
					s
						.logText()
						.split("\n")
						.filter((line) => /clone|inherit/i.test(line))
						.map((line) => line.slice(0, 240)),
				)} twoFirstUsers=${JSON.stringify(userTexts(s.bodies().find((body) => userTexts(body).some((text) => text.includes("RT_TWO_FIRST")))).map((text) => text.slice(0, 60)))}`,
			);
			if (ownedSessions) {
				expect(second.sessionId).not.toBe(first.sessionId);
				expect(second.sessionFile).not.toBe(first.sessionFile);
				expect(sessions).toContain(first.sessionId);
				expect(sessions).toContain(second.sessionId);
				// The first process's session holds no drop: it sends its own
				// message as before.
				const texts = userTexts(oneAfter.at(-1));
				expect(texts).not.toContain(placeholder);
				expect(texts.some((text) => text.includes("RT_RICH_A"))).toBe(true);
			} else {
				expect(second.sessionId).toBe(first.sessionId);
				const texts = userTexts(oneAfter.at(-1));
				expect(texts).toContain(placeholder);
				expect(texts.some((text) => text.includes("RT_RICH_A"))).toBe(false);
			}
		});
	}, 900_000);

	// Before 19.4.2 no message has a rich copy, so the first-pass comparison
	// does not run; the changed-byte case is a rich-host case.
	for (const changed of richHost ? [false, true] : [false])
		test(changed
			? "after a restart, edited rich-row history is sent without any kept reasoning"
			: richHost
				? "after a restart, unchanged rich-row history is sent without any kept reasoning"
				: "after a restart, kept reasoning in front of bytes identical to the saved request is kept", async () => {
			await withSession(changed ? "restart-changed" : "restart", async (s) => {
				const rpc = await s.start();
				const before: Body[] = [];
				for (const text of ["RT_FIRST", RICH, "RT_SECOND", "RT_THIRD"])
					before.push(...(await s.turn(rpc, text)));
				const last = before.at(-1);
				const keptBefore = keptSignatures(last);
				expect(keptBefore.length).toBeGreaterThan(1);
				const { sessionFile, sessionId } = await s.state(rpc);
				await rpc.shutdown();
				if (changed) {
					// One byte of a typed message that kept reasoning stands
					// behind, changed while the host is stopped.
					const file = readFileSync(sessionFile, "utf8");
					expect(file.split("RT_SECOND").length).toBeGreaterThan(1);
					writeFileSync(sessionFile, file.replaceAll("RT_SECOND", "RT_SECONd"));
				}
				const again = await s.start({ hostArgs: ["--session", sessionFile] });
				const after = await s.turn(again, "RT_AFTER_RESTART");
				expect(after).toHaveLength(1);
				expect((await s.state(again)).sessionId).toBe(sessionId);
				const firstAfter = after[0];
				expect(userTexts(firstAfter).at(-1)).toContain("RT_AFTER_RESTART");
				const keptAfter = keptSignatures(firstAfter);
				const log = s.logText();
				console.info(
					`restart${changed ? " (one byte changed)" : ""}: kept before ${JSON.stringify(keptBefore)}, kept after ${JSON.stringify(keptAfter)}; ${JSON.stringify(
						log
							.split("\n")
							.filter((line) => line.includes("first pass of this process"))
							.map((line) => line.slice(-160)),
					)}`,
				);
				if (!changed) {
					if (richHost) {
						// The legacy Magic Context policy on master keeps reasoning
						// up to the first changed message. Magic Context 0.50 strips
						// it all here: unchanged user text does not prove the full
						// prefix required by the strict served-prefix policy.
						expect(
							userTexts(firstAfter).some((text) => text.includes("RT_SECOND")),
						).toBe(true);
						expect(keptAfter).toEqual([]);
					} else {
						expect(keptAfter.slice(0, keptBefore.length)).toEqual(keptBefore);
						expect(keptAfter.length).toBe(keptBefore.length + 1);
					}
					return;
				}
				// The legacy Magic Context policy on master keeps reasoning
				// up to the first changed message. Magic Context 0.50 strips
				// it all when the resumed history cannot prove the complete
				// prefix required by the strict served-prefix policy.
				const messages = firstAfter?.messages ?? [];
				const changedAt = messages.findIndex(
					(message) =>
						message.role === "user" &&
						textOf(message.content).includes("RT_SECONd"),
				);
				expect(changedAt).toBeGreaterThan(0);
				expect(keptAfter).toEqual([]);
			});
		}, 900_000);
});
