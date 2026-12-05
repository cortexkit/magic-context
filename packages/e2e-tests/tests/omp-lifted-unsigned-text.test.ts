import { expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import {
	mkdirSync,
	readdirSync,
	readFileSync,
	realpathSync,
	statSync,
} from "node:fs";
import { join } from "node:path";
import { PiTestHarness } from "../src/pi-harness";

// Issue 1067 on a real Oh My Pi host with the mock provider: a model behind a
// Responses gateway writes its reasoning inline and echoes Magic Context's tag
// notation in front of each visible piece. Oh My Pi lifts every span into a
// thinking block; Magic Context's assistant-message hook removes the notation
// from each visible piece, and Oh My Pi drops the signature of every block
// the hook changed while the stored item keeps the model's text (it cannot
// pair three text blocks with one output_text part). Before the hook's
// cleanup was read, every later request to the same model was refused.
//
// Oh My Pi before the assistant_message event (18.2.6) never runs the hook:
// there the blocks keep the notation and their signatures, and this reply
// shape does not arise.

const R = [
	"Plan: list the fixture files.",
	"Then read the second one.",
	"Finally compare sizes.",
];
const V = [
	"First visible paragraph.",
	"Second visible paragraph.",
	"Third visible paragraph.",
];
const reported = `<thinking>${R[0]}</thinking>§1001§ ${V[0]}<thinking>${R[1]}</thinking>\n§102§ ${V[1]}<thinking>${R[2]}</thinking>§1003§ ${V[2]}`;
const withCall = `<thinking>${R[0]}</thinking>§1001§ ${V[0]}<thinking>${R[1]}</thinking>§1002§ ${V[1]}`;

const message = (text: string) => ({
	type: "message",
	role: "assistant",
	status: "completed",
	content: [{ type: "output_text", text, annotations: [] }],
});

const cases = [
	{ name: "three spans, each visible piece with echoed notation", output: [message(reported)], text: reported },
	{
		name: "two spans and a tool call",
		output: [
			message(withCall),
			{
				type: "function_call",
				call_id: "call_1067_read",
				name: "read",
				arguments: '{"path":"fixture-1067.txt"}',
			},
		],
		text: withCall,
	},
] as const;

function assertIsolatedStores(root: string, host: PiTestHarness): void {
	const paths = [
		...new Set(
			execFileSync("lsof", ["-Fn", "-p", String(host.hostPid)], {
				encoding: "utf8",
			})
				.split("\n")
				.filter((line) => /^n\/.*\.db(?:-wal|-shm)?$/u.test(line))
				.map((line) => line.slice(1)),
		),
	];
	expect(paths).toContain(host.contextDbPath());
	expect(paths.every((path) => path.startsWith(`${root}/`))).toBe(true);
	console.info(`lsof -p ${host.hostPid}: ${JSON.stringify(paths)}`);
}

/** Every request-check refusal the plugin logged under `root`, row diagnostics only. */
function refusals(root: string): string[] {
	const lines: string[] = [];
	const walk = (dir: string) => {
		for (const name of readdirSync(dir)) {
			const path = join(dir, name);
			let isDirectory = false;
			try {
				isDirectory = statSync(path).isDirectory();
			} catch {
				continue;
			}
			if (isDirectory) walk(path);
			else if (name.endsWith(".log"))
				for (const line of readFileSync(path, "utf8").split("\n")) {
					const at = line.indexOf("expectedRows=");
					if (at !== -1) lines.push(line.slice(Math.max(0, at - 10)));
					const text = line.indexOf("dispatch assistant text comparison");
					if (text !== -1) lines.push(line.slice(text));
				}
		}
	};
	walk(root);
	return lines;
}

for (const scenario of cases)
	test(`OMP lifted reasoning with hook-rewritten text: ${scenario.name}`, async () => {
		const tmp = process.env.TMPDIR!;
		const root = join(
			realpathSync(tmp),
			"magic-context",
			`omp-lifted-unsigned-${cases.indexOf(scenario)}`,
		);
		mkdirSync(root, { recursive: true });
		process.env.TMPDIR = root;
		let host: PiTestHarness | undefined;
		try {
			host = await PiTestHarness.create({
				host: "omp",
				ompMockApi: "openai-responses",
				magicContextConfig: {
					compaction: { enabled: true },
					protected_tags: 1,
					execute_threshold_percentage: 95,
					dreamer: { disable: true },
					compressor: { enabled: false },
				},
			});
			const session = await host.createSession();
			assertIsolatedStores(root, host);
			host.mock.enqueue({
				openaiOutput: [...scenario.output],
				usage: { input_tokens: 100, output_tokens: 10 },
			});
			await host.sendPrompt(session, "1067 unsigned first");

			const state = await host.getState();
			const entries = readFileSync(state.sessionFile!, "utf8")
				.trim()
				.split("\n")
				.map((line) => JSON.parse(line));
			const reply = entries.find(
				(entry) =>
					entry.type === "message" && entry.message.role === "assistant",
			).message;
			const texts = reply.content.filter(
				(block: { type: string }) => block.type === "text",
			);
			expect(reply.providerPayload.items[0].content[0].text).toBe(
				scenario.text,
			);
			if (texts.every((block: object) => "textSignature" in block)) {
				// No assistant_message hook on this host: the notation stays in
				// the blocks and they keep their signatures.
				expect(texts[0].text).toStartWith("§1001§ ");
				console.info("host without assistant_message: shape does not arise");
				return;
			}
			expect(texts.map((block: { text: string }) => block.text)).toEqual(
				V.slice(0, texts.length),
			);
			expect(texts.some((block: object) => "textSignature" in block)).toBe(
				false,
			);

			const sendAndCount = async (label: string, warm: boolean) => {
				const before = host!.requests().length;
				await host!.sendPrompt(session, label);
				const sent = host!.requests().length - before;
				if (sent === 0)
					throw new Error(
						`${label} was not sent: ${JSON.stringify(refusals(root).slice(-3))} ${host!
							.diagnostics()
							.split("\n")
							.filter((line) => line.includes("assistant text comparison"))
							.slice(-1)
							.join("")}`,
					);
				if (!warm) return;
				const last = host!.requests().at(-1)!;
				// The same model gets the stored text, notation and spans included.
				const replayed = (last.body.input as any[])
					.filter((item) => item.type === "message" && item.role === "assistant")
					.map((item) => item.content.map((part: any) => part.text).join(""));
				expect(replayed).toContain(scenario.text);
			};
			for (let turn = 1; turn <= 5; turn++)
				await sendAndCount(`1067 unsigned turn ${turn}`, true);
			assertIsolatedStores(root, host);

			// A reloaded session may rebuild the reply from its blocks instead of
			// replaying the stored item; either form must be sent.
			await host.restart();
			assertIsolatedStores(root, host);
			for (let turn = 1; turn <= 2; turn++)
				await sendAndCount(`1067 unsigned after restart ${turn}`, false);
			expect(refusals(root)).toEqual([]);
		} finally {
			await host?.dispose();
			process.env.TMPDIR = tmp;
		}
	}, 600_000);
