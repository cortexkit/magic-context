import { expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import {
	existsSync,
	mkdirSync,
	readdirSync,
	readFileSync,
	realpathSync,
	writeFileSync,
} from "node:fs";
import { join } from "node:path";
import { PiTestHarness } from "../src/pi-harness";
import { resolvePiPackageJson } from "../src/pi-runner/spawn";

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

// A second extension loaded after Magic Context adds one text user message to
// every request (the shape of Superpowers, issue 895); the full-request check
// accepts such a row when it is not session content. On Oh My Pi 19.4.2+ a
// typed message is sent from its rich text; while that row went out untagged
// it equalled session text and every request was refused ("foreign rule=3
// reason=session-content"). Anthropic Messages (full requests), a mention
// prompt, a bound model mention (an atom the host renders), and a resumed
// session.

const hostVersion = JSON.parse(
	readFileSync(resolvePiPackageJson("omp"), "utf8"),
).version as string;
const richHost = Number(hostVersion.split(".")[0]) >= 19;
const FOREIGN = "FOREIGN_BOOTSTRAP: use your skills before answering.";

type Body = { messages?: { role: string; content: unknown }[] };
const userTexts = (body: Body) =>
	(body.messages ?? [])
		.filter((message) => message.role === "user")
		.map((message) =>
			typeof message.content === "string"
				? message.content
				: Array.isArray(message.content)
					? message.content
							.map((part: { text?: string }) => part.text ?? "")
							.join("")
					: "",
		);

test(`OMP ${hostVersion}: rich typed messages beside an extension's added row are sent, also after resume`, async () => {
	const tmp = process.env.TMPDIR!;
	const root = join(
		realpathSync(tmp),
		"magic-context",
		"omp-rich-text-foreign-rows",
	);
	mkdirSync(root, { recursive: true });
	const log = join(root, `magic-context-${process.pid}-${Date.now()}.log`);
	const previousLog = process.env.MAGIC_CONTEXT_LOG_PATH;
	process.env.TMPDIR = root;
	process.env.MAGIC_CONTEXT_LOG_PATH = log;
	const extension = join(root, `foreign-row-${process.pid}.ts`);
	writeFileSync(
		extension,
		`export default function(pi) {
  pi.on('context', (event) => ({ messages: [...event.messages, { role: 'user', content: [{ type: 'text', text: ${JSON.stringify(FOREIGN)} }], timestamp: Date.now() }] }));
}
`,
	);
	let host: PiTestHarness | undefined;
	try {
		await waitForNoOmpDaemon();
		host = await PiTestHarness.create({
			host: "omp",
			extensionsAfterMagicContext: [extension],
			magicContextConfig: {
				dreamer: { disable: true },
				compressor: { enabled: false },
				memory: { enabled: false },
			},
		});
		const harness = host;
		const isolated = () => {
			const paths = [
				...new Set(
					execFileSync("lsof", ["-Fn", "-p", String(harness.hostPid)], {
						encoding: "utf8",
						stdio: ["ignore", "pipe", "ignore"],
					})
						.split("\n")
						.filter((line) => /^n\/.*\.db(?:-wal|-shm)?$/u.test(line))
						.map((line) => line.slice(1)),
				),
			];
			expect(
				paths.every((path) => path.startsWith(`${harness.env.baseDir}/`)),
			).toBe(true);
			console.info(`lsof -p ${harness.hostPid}: ${JSON.stringify(paths)}`);
		};
		const session = await harness.createSession();
		isolated();
		await harness.sendPrompt(session, "RT_FOREIGN_A see issue://42 now");
		// On 18.2.6 a model mention left the submitted turn without the terminal
		// event this harness waits for (it raised extension UI requests); the
		// mention only matters from 19.4.2, where it becomes a bound atom.
		await harness.sendPrompt(
			session,
			richHost
				? "RT_FOREIGN_B ask ^mock/mock-model please"
				: "RT_FOREIGN_B plain please",
		);
		await harness.restart();
		isolated();
		await harness.sendPrompt(
			session,
			"RT_FOREIGN_C see issue://43 after resume",
		);
		const refusals = existsSync(log)
			? readFileSync(log, "utf8")
					.split("\n")
					.filter(
						(line) =>
							line.includes("CONTEXT REFUSED") ||
							line.includes("differed from the list's rendering"),
					)
			: [];
		expect(refusals).toEqual([]);
		const bodies = harness.requests().map((request) => request.body as Body);
		for (const marker of ["RT_FOREIGN_A", "RT_FOREIGN_B", "RT_FOREIGN_C"]) {
			const carrying = bodies.filter((body) =>
				userTexts(body).some((text) => text.includes(marker)),
			);
			expect(carrying.length).toBeGreaterThan(0);
			for (const body of carrying) {
				// The added row is still sent, once, under the existing rule.
				expect(
					userTexts(body).filter((text) => text.includes(FOREIGN)).length,
				).toBe(1);
				const row = userTexts(body).find((text) => text.includes(marker)) ?? "";
				// The host puts its date reminder in front of the first user text.
				expect(row).toMatch(
					new RegExp(
						`^(?:<system-reminder>[\\s\\S]*?</system-reminder>\\n)?§\\d+§ ${marker}`,
					),
				);
			}
		}
		if (richHost) {
			const model =
				bodies
					.flatMap(userTexts)
					.find((text) => text.includes("RT_FOREIGN_B")) ?? "";
			expect(model).toMatch(
				/^§\d+§ RT_FOREIGN_B ask <MDL id="1" agent="m1" [^>]*\/> please$/,
			);
		}
	} finally {
		try {
			await host?.dispose();
		} finally {
			// Oh My Pi 19.x can leave a worker daemon; end only processes whose
			// environment points into this test's own root, so a later test in the
			// same run does not meet it.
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
			process.env.TMPDIR = tmp;
			if (previousLog === undefined) delete process.env.MAGIC_CONTEXT_LOG_PATH;
			else process.env.MAGIC_CONTEXT_LOG_PATH = previousLog;
		}
	}
}, 300_000);
