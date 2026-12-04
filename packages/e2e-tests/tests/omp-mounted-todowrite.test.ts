import { expect, test } from "bun:test";
import { computeSyntheticCallId } from "../../plugin/src/hooks/magic-context/todo-view";
import { inspectHostOpenFiles } from "../src/host-open-files";
import { PiTestHarness } from "../src/pi-harness";
import { resolvePiPackageJson } from "../src/pi-runner/spawn";

const { version } = await Bun.file(resolvePiPackageJson("omp")).json();
const todos = [{ content: "Keep the mounted todo in progress", status: "in_progress", priority: "high" }];
const snapshot = JSON.stringify(todos);
const usage = { input_tokens: 1_000, output_tokens: 20, cache_creation_input_tokens: 0 };
type WireMessage = { role: string; content: unknown };

// Older OMP versions use a different shell transport. Direct calls are
// exercised on both versions by todo-synthesis.test.ts.
test.skipIf(!Bun.semver.satisfies(version, ">=19.1.0"))(
	"OMP stores a shell-mounted todowrite and replays its synthetic pair after a flush",
	async () => {
		const host = await PiTestHarness.create({
			host: "omp",
			// Use OMP's default command transport instead of forcing direct calls.
			piSettingsExtra: { tools: { intentTracing: false } },
			magicContextConfig: { todowrite: { enabled: true } },
		});
		try {
			const sessionId = await host.createSession();
			let scripted = false;
			const parentCallId = "toolu_mounted_todo";
			const prompt = "Update the task list using the shell command.";
			host.mock.setDefault({ text: "Task list updated.", usage });
			host.mock.addMatcher((body) => {
				if (scripted || !JSON.stringify(body.messages).includes(prompt)) return null;
				const names = (body.tools as Array<{ name: string }>).map(({ name }) => name);
				const shell = names.find((name) => name === "_bash" || name === "bash");
				expect(shell).toBeDefined();
				expect(names).not.toContain("_todowrite");
				expect(names).not.toContain("todowrite");
				expect(JSON.stringify(body.system)).toContain("`todowrite` — Manage the session task list.");
				scripted = true;
				return {
					content: [{
						type: "tool_use",
						id: parentCallId,
						name: shell!,
						input: { command: `todowrite --json '${JSON.stringify({ todos })}'`, description: "Update todos" },
					}],
					stop_reason: "tool_use",
					usage,
				};
			});
			const turn = await host.sendPrompt(sessionId, prompt);
			const pid = host.hostPid;
			if (pid === undefined) throw new Error("Expected a running OMP process");
			const { databases } = inspectHostOpenFiles(pid, host.env.baseDir, host.contextDbPath());
			console.info(`lsof -p ${pid}: ${JSON.stringify([...new Set(databases)])}`);
			expect(scripted).toBe(true);
			const messagesAfterTool = await host.getMessages();
			const result = messagesAfterTool.find((message) =>
				message.role === "toolResult" && message.toolName === "bash");
			if (!result) throw new Error(`OMP did not execute the shell call: ${JSON.stringify(messagesAfterTool)}\n${turn.stderr}`);
			expect(result).toMatchObject({ role: "toolResult", toolName: "bash", isError: false });
			expect(JSON.stringify(result?.content)).toContain(todos[0]!.content);
			const row = host.contextDb().query<{ last_todo_state: string }, [string]>(
				"SELECT last_todo_state FROM session_meta WHERE session_id = ?",
			).get(sessionId);
			expect(row?.last_todo_state).toBe(snapshot);

			await host.invokeExtensionCommand("ctx-flush");
			host.mock.reset();
			host.mock.setDefault({ text: "Continuing after the flush.", usage });
			await host.sendPrompt(sessionId, "Continue after flushing the context.");
			const callId = computeSyntheticCallId(snapshot);
			const messages = host.mock.requests()[0]!.body.messages as WireMessage[];
			const pairAt = messages.findIndex((message) => message.role === "assistant" &&
				Array.isArray(message.content) && message.content.some((block) =>
					block.type === "tool_use" && block.id === callId &&
					["todowrite", "_todowrite"].includes(block.name) &&
					JSON.stringify(block.input.todos) === snapshot));
			expect(pairAt).toBeGreaterThanOrEqual(0);
			expect(messages[pairAt + 1]).toMatchObject({
				role: "user",
				content: expect.arrayContaining([expect.objectContaining({ type: "tool_result", tool_use_id: callId })]),
			});
		} finally {
			await host.dispose();
		}
	},
);
