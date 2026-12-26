import { expect, test } from "bun:test";
import { mkdirSync, realpathSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { inspectHostOpenFiles } from "../src/host-open-files";
import { PiTestHarness } from "../src/pi-harness";
import { resolvePiHostInvocation } from "../src/pi-runner/spawn";

const marker = "Completed partial answer before the tool call";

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

function capturedItems(input: unknown): Array<{
	type: string;
	role?: string;
	phase?: string;
	content?: Array<{ text?: string }>;
}> {
	if (!Array.isArray(input))
		throw new Error("Expected a captured Responses input array");
	return input;
}

test("OMP Responses sends partial_answer history on a tool continuation and a fresh load", async () => {
	const { packageJson } = resolvePiHostInvocation("omp");
	const { version } = (await Bun.file(packageJson).json()) as {
		version: string;
	};
	// This is an assertion about the installed test host, not a way for the
	// plugin to choose which prepared form it accepts.
	const typedPhase = Bun.semver.satisfies(version, ">=18.22.1")
		? "partial_answer"
		: undefined;
	const tmp = process.env.TMPDIR!;
	const root = join(
		realpathSync(tmp),
		"magic-context",
		"omp-responses-partial-answer",
	);
	mkdirSync(root, { recursive: true });
	process.env.TMPDIR = root;
	let host: PiTestHarness | undefined;
	try {
		host = await PiTestHarness.create({
			host: "omp",
			ompMockApi: "openai-responses",
			ompMockModels: [
				{
					id: "gpt-partial-fixture",
					name: "Fixture",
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
		const fixture = join(harness.workdir, "fixture.txt");
		writeFileSync(fixture, "Fixture tool result\n");
		harness.mock.enqueue({
			usage: { input_tokens: 110, output_tokens: 30 },
			openaiOutput: [
				{
					type: "reasoning",
					id: "rs_partial",
					summary: [
						{ type: "summary_text", text: "Reasoning before the reply" },
					],
				},
				{
					type: "message",
					id: "msg_partial",
					role: "assistant",
					phase: "partial_answer",
					status: "completed",
					content: [{ type: "output_text", text: marker, annotations: [] }],
				},
				{
					type: "function_call",
					id: "fc_partial",
					call_id: "call_partial",
					name: "read",
					arguments: JSON.stringify({ path: fixture }),
					status: "completed",
				},
			],
		});
		async function prompt(text: string, count: number) {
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
			return capturedItems(sent[sent.length - 1].body.input);
		}
		const continuation = await prompt("Run the fixture tool", 2);
		expect(continuation).toContainEqual(
			expect.objectContaining({
				type: "function_call_output",
				call_id: "call_partial",
				output: expect.stringContaining("Fixture tool result"),
			}),
		);
		expect(continuation).toContainEqual(
			expect.objectContaining({
				role: "assistant",
				phase: "partial_answer",
				content: [expect.objectContaining({ text: `§2§ ${marker}` })],
			}),
		);

		const pid = harness.hostPid;
		await harness.restart();
		expect(harness.hostPid).not.toBe(pid);
		assertIsolatedStores(harness);
		const loaded = await prompt("Continue after loading the saved session", 1);
		const rebuilt = loaded.find(
			(item) =>
				item.role === "assistant" &&
				item.content?.some((part) => part.text === `§2§ ${marker}`),
		);
		expect(rebuilt).toBeDefined();
		expect(rebuilt?.phase).toBe(typedPhase);
		console.info(
			`OMP ${version}: native phase=partial_answer; rebuilt phase=${rebuilt?.phase ?? "absent"}`,
		);
		assertIsolatedStores(harness);
	} finally {
		try {
			await host?.dispose();
		} finally {
			process.env.TMPDIR = tmp;
		}
	}
}, 180_000);
