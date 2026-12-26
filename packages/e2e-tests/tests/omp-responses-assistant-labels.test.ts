import { expect, test } from "bun:test";
import { inspectHostOpenFiles } from "../src/host-open-files";
import { PiTestHarness } from "../src/pi-harness";
import { resolvePiHostInvocation } from "../src/pi-runner/spawn";

const firstReply = "This reply came from the provider without a number.";
type Item = { role?: string; content?: { text?: string }[] };

for (const api of ["openai-codex-responses", "openai-responses"] as const) {
	test(`OMP ${api} labels a native reply the first time it enters history`, async () => {
		const harness = await PiTestHarness.create({
			host: "omp",
			ompMockApi: api,
			magicContextConfig: {
				execute_threshold_percentage: 95,
				dreamer: { disable: true },
				compressor: { enabled: false },
			},
		});
		try {
			const session = await harness.createSession();
			const pid = harness.hostPid;
			if (pid === undefined) throw new Error("Expected a running OMP process");
			inspectHostOpenFiles(pid, harness.env.baseDir, harness.contextDbPath());
			harness.mock.enqueue({
				usage: { input_tokens: 110, output_tokens: 30 },
				openaiOutput: [
					{
						type: "message",
						id: "msg_first_reply",
						role: "assistant",
						phase: "commentary",
						status: "completed",
						content: [
							{ type: "output_text", text: firstReply, annotations: [] },
						],
					},
				],
			});
			await harness.sendPrompt(session, "First prompt");
			await harness.sendPrompt(session, "Second prompt");
			const previous = harness.requests();
			expect(previous).toHaveLength(2);
			const history = (input: unknown) => {
				if (!Array.isArray(input))
					throw new Error("Expected Responses input items");
				return (input as Item[]).filter((item) => item.role === "assistant");
			};
			expect(history(previous[0].body.input)).toEqual([]);
			const second = history(previous[1].body.input);
			const { version } = await Bun.file(
				resolvePiHostInvocation("omp").packageJson,
			).json();
			console.info(
				`OMP ${version} ${api} second request assistant items: ${JSON.stringify(second)}`,
			);
			expect(second).toHaveLength(1);
			expect(second[0].content?.[0].text).toBe(`§2§ ${firstReply}`);
			await harness.sendPrompt(session, "Third prompt");
			const third = history(harness.requests()[2].body.input);
			expect(JSON.stringify(third[0])).toBe(JSON.stringify(second[0]));
			await harness.restart();
			await harness.sendPrompt(session, "Fourth prompt after restart");
			const fourth = history(harness.requests()[3].body.input);
			expect(fourth[0].content?.[0].text).toBe(`§2§ ${firstReply}`);
		} finally {
			await harness.dispose();
		}
	}, 180_000);
}
