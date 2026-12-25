import { expect, test } from "bun:test";
import { mkdirSync, realpathSync } from "node:fs";
import { join } from "node:path";
import { inspectHostOpenFiles } from "../src/host-open-files";
import { PiTestHarness } from "../src/pi-harness";

const ICON = String.fromCodePoint(0xf0297);
/** The second and third hold characters the host rewrites for a Claude model. */
const PROMPTS = [
	"control hello",
	`icon ${ICON} hello`,
	`literal ${String.fromCodePoint(0x27e6)}Uf0297${String.fromCodePoint(0x27e7)} hello`,
];

function assertIsolatedStores(host: PiTestHarness): void {
	const pid = host.hostPid;
	if (pid === undefined) throw new Error("Expected a running OMP process");
	const { databases } = inspectHostOpenFiles(
		pid,
		host.env.baseDir,
		host.contextDbPath(),
	);
	expect(
		databases.every((path) => path.startsWith(`${host.env.baseDir}/`)),
	).toBe(true);
	console.info(`lsof -p ${pid}: ${JSON.stringify([...new Set(databases)])}`);
}

// Oh My Pi gives a Claude model icons as tokens such as ⟦Uf0297⟧ and explains
// them once in each request. After a restart it also rebuilds earlier answers
// from the session, where they hold the icon again, and Magic Context compares
// their text. Goes red when Magic Context predicts them with the icon itself:
// every prompt after the restart is refused then.
test("OMP sends a Claude chat with icons in it, also after a restart", async () => {
	const tmp = process.env.TMPDIR!;
	const root = join(realpathSync(tmp), "magic-context", "omp-rewritten-icons");
	mkdirSync(root, { recursive: true });
	process.env.TMPDIR = root;
	let host: PiTestHarness | undefined;
	try {
		host = await PiTestHarness.create({
			host: "omp",
			ompMockApi: "openai-responses",
			ompMockModels: [
				{
					id: "claude-sonnet-4-5",
					name: "Fixture",
					// The host does not replay a stored answer on another connection.
					compat: { connectionBoundNativeHistory: true },
				},
			],
			magicContextConfig: {
				execute_threshold_percentage: 95,
				dreamer: { disable: true },
				compressor: { enabled: false },
			},
		});
		const harness = host;
		const session = await harness.createSession();
		assertIsolatedStores(harness);
		const send = async (prompt: string, reply: string): Promise<string> => {
			harness.mock.enqueue({
				text: reply,
				usage: { input_tokens: 100, output_tokens: 10 },
			});
			const before = harness.requests().length;
			await harness.sendPrompt(session, prompt);
			const sent = harness.requests().slice(before);
			if (sent.length !== 1) {
				const last = (await harness.getMessages()).findLast(
					(message) => message.role === "assistant",
				);
				throw new Error(
					`${JSON.stringify(prompt)} made ${sent.length} requests: ${last?.errorMessage ?? "no OMP assistant error"}`,
				);
			}
			return JSON.stringify(sent[0].body);
		};
		const notices = (body: string) => body.split("<glyph-tokens>").length - 1;

		expect(notices(await send(PROMPTS[0], "Hello."))).toBe(0);
		for (const prompt of PROMPTS.slice(1)) {
			const body = await send(prompt, "Seen ⟦Uf0297⟧ there.");
			expect(body).toContain("icon ⟦Uf0297⟧ hello");
			expect(body).not.toContain(ICON);
			expect(notices(body)).toBe(1);
		}
		// The host stores what the model wrote as the icon it stands for.
		expect(JSON.stringify(await harness.getMessages())).toContain(
			`Seen ${ICON} there.`,
		);

		await harness.restart();
		assertIsolatedStores(harness);
		for (const prompt of PROMPTS) {
			const body = await send(prompt, "Hello again.");
			expect(body).toContain("Seen ⟦Uf0297⟧ there.");
			expect(body).toContain("literal ⟦E⟧Uf0297⟧ hello");
			expect(body).not.toContain(ICON);
			expect(notices(body)).toBe(1);
		}
	} finally {
		await host?.dispose();
		process.env.TMPDIR = tmp;
	}
}, 600_000);
