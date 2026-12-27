import { expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { mkdirSync, realpathSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { PiTestHarness } from "../src/pi-harness";

const A = "gpt-fixture-a";
const B = "gpt-fixture-b";
const marker = "Visible pre-tool fixture text";
const taggedMarker = `§2§ ${marker}`;

function assertIsolatedStores(host: PiTestHarness): void {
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
	expect(paths.every((path) => path.startsWith(`${host.env.baseDir}/`))).toBe(
		true,
	);
	console.info(`lsof -p ${host.hostPid}: ${JSON.stringify(paths)}`);
}

function originalReply(input: unknown): {
	phase?: string;
	content: Array<{ text: string }>;
} {
	if (!Array.isArray(input))
		throw new Error("Expected a captured Responses input array");
	const reply = input.find(
		(item) =>
			item.type === "message" &&
			item.role === "assistant" &&
			item.content.some((part: { text?: string }) =>
				part.text?.endsWith(marker),
			),
	);
	if (!reply)
		throw new Error("Original assistant item did not reach the provider");
	return reply;
}

test("OMP Responses sends signed history after switching models and after a fresh load", async () => {
	const tmp = process.env.TMPDIR!;
	const root = join(
		realpathSync(tmp),
		"magic-context",
		"omp-responses-signed-switch",
	);
	mkdirSync(root, { recursive: true });
	process.env.TMPDIR = root;
	let host: PiTestHarness | undefined;
	try {
		host = await PiTestHarness.create({
			host: "omp",
			ompMockApi: "openai-responses",
			// Use a model whose stored reply items are tied to the provider session
			// that produced them, so that after a new provider session the host has
			// to rebuild the old turn from its visible blocks and cannot replay the
			// stored items.
			ompMockModels: [
				{
					id: A,
					name: "Fixture A",
					compat: { connectionBoundNativeHistory: true },
				},
				{
					id: B,
					name: "Fixture B",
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
		const fixture = join(harness.workdir, "fixture.txt");
		writeFileSync(fixture, "Fixture tool result\n");
		const session = await harness.createSession();
		assertIsolatedStores(harness);
		const reasoning = (i: number) => ({
			type: "reasoning",
			id: `rs_fixture_${i}`,
			summary: [{ type: "summary_text", text: `Original reasoning ${i}` }],
		});
		harness.mock.enqueue({
			usage: { input_tokens: 110, output_tokens: 30 },
			openaiOutput: [
				reasoning(0),
				reasoning(1),
				{
					type: "message",
					id: "msg_fixture",
					role: "assistant",
					phase: "commentary",
					status: "completed",
					content: [{ type: "output_text", text: marker, annotations: [] }],
				},
				{
					type: "function_call",
					id: "fc_fixture",
					call_id: "call_fixture",
					name: "read",
					arguments: JSON.stringify({ path: fixture }),
					status: "completed",
				},
			],
		});
		async function prompt(text: string, model: string, count = 1) {
			const before = harness.requests().length;
			await harness.sendPrompt(session, text);
			const sent = harness.requests().slice(before);
			if (sent.length !== count) {
				const last = (await harness.getMessages()).findLast(
					(message) => message.role === "assistant",
				);
				throw new Error(
					`prompt=${text} expected=${count} received=${sent.length}; ${last?.errorMessage ?? "no OMP assistant error"}`,
				);
			}
			expect(sent.map((request) => request.body.model)).toEqual(
				Array(count).fill(model),
			);
			return sent[sent.length - 1].body.input;
		}
		const warm = await prompt("Run the fixture tool under model A", A, 2);
		expect(warm).toContainEqual(
			expect.objectContaining({
				type: "function_call_output",
				call_id: "call_fixture",
				output: expect.stringContaining("Fixture tool result"),
			}),
		);
		expect(originalReply(warm)).toMatchObject({
			phase: "commentary",
			content: [{ text: taggedMarker }],
		});
		await harness.setModel("mock", B);
		await prompt("Continue under model B", B);
		await harness.setModel("mock", A);
		const switchedBack = await prompt("Continue back under model A", A);
		expect(originalReply(switchedBack)).toMatchObject({
			phase: "commentary",
			content: [{ text: taggedMarker }],
		});

		const pid = harness.hostPid;
		await harness.restart();
		expect(harness.hostPid).not.toBe(pid);
		assertIsolatedStores(harness);
		const loaded = await prompt("Continue under model A after fresh load", A);
		expect(originalReply(loaded)).toMatchObject({
			phase: "commentary",
			content: [{ text: taggedMarker }],
		});
		assertIsolatedStores(harness);
	} finally {
		try {
			await host?.dispose();
		} finally {
			process.env.TMPDIR = tmp;
		}
	}
}, 180_000);
