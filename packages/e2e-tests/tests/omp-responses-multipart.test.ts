import { expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { mkdirSync, readFileSync, realpathSync } from "node:fs";
import { join } from "node:path";
import { createCtxReduceTool } from "../../pi-plugin/src/tools/ctx-reduce";
import {
	_resetHarnessForTesting,
	getHarness,
	setHarness,
} from "../../plugin/src/shared/harness";
import { Database } from "../../plugin/src/shared/sqlite";
import { PiTestHarness } from "../src/pi-harness";

const outputText = (text: string) => ({
	type: "output_text",
	text,
	annotations: [],
});
const multipart = {
	type: "message",
	id: "msg_multipart",
	role: "assistant",
	status: "completed",
	phase: "commentary",
	content: [outputText("first"), outputText("second")],
};
const siblingText = "retained sibling";
const sibling = {
	...multipart,
	id: "msg_retained",
	phase: "final_answer",
	content: [outputText(siblingText)],
};

function assertIsolatedStores(root: string, host: PiTestHarness): void {
	const paths = execFileSync("lsof", ["-Fn", "-p", String(host.hostPid)], {
		encoding: "utf8",
	})
		.split("\n")
		.filter((line) => /^n\/.*\.db(?:-wal|-shm)?$/u.test(line))
		.map((line) => line.slice(1));
	expect(paths).toContain(host.contextDbPath());
	expect(paths.every((path) => path.startsWith(`${root}/`))).toBe(true);
	console.info(
		`lsof -p ${host.hostPid}: ${JSON.stringify([...new Set(paths)])}`,
	);
}

function assistantItems(input: unknown): Array<{
	type: string;
	phase?: string;
	role: string;
	content: Array<{ text: string }>;
}> {
	if (!Array.isArray(input))
		throw new Error("Expected a captured Responses input array");
	return input.filter(
		(row) => row.type === "message" && row.role === "assistant",
	);
}

const scenarios = [
	[
		"labels the first output text without changing the multipart shape",
		"replay",
	],
	[
		"sends one multipart placeholder on flush alongside a retained sibling",
		"keep",
	],
	["accepts flush when the only assistant text is dropped whole", "remove"],
] as const;

for (const [name, variant] of scenarios) {
	test(`OMP Responses ${name}`, async () => {
		const output = variant === "keep" ? [multipart, sibling] : [multipart];
		const tmp = process.env.TMPDIR!;
		const root = join(
			realpathSync(tmp),
			"magic-context",
			"omp-responses-multipart",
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
				openaiOutput: output,
				usage: { input_tokens: 100, output_tokens: 10 },
			});
			await host.sendPrompt(session, "1067 minimal first");
			expect(host.requests().map((request) => request.path)).toEqual([
				expect.stringMatching(/\/responses$/u),
			]);

			const state = await host.getState();
			expect(state.sessionFile?.startsWith(`${root}/`)).toBe(true);
			const entries = readFileSync(state.sessionFile!, "utf8")
				.trim()
				.split("\n")
				.map((line) => JSON.parse(line));
			const entry = entries.find(
				(entry) =>
					entry.type === "message" && entry.message.role === "assistant",
			);
			expect(entry.message.content).toMatchObject(
				output.map(({ content }) => ({
					type: "text",
					text: content.map(({ text }) => text).join(""),
				})),
			);
			expect(entry.message.providerPayload.items).toMatchObject(output);

			await host.sendPrompt(session, "1067 minimal second");
			const requests = host.requests();
			if (requests.length !== 2) {
				const lastAssistant = (await host.getMessages()).findLast(
					(message) => message.role === "assistant",
				);
				throw new Error(
					`Second prompt did not reach Responses mock: requests=${requests.length}; ${lastAssistant?.errorMessage ?? "no host error"}`,
				);
			}
			expect(assistantItems(requests[1].body.input)).toEqual(
				output.map(({ phase, content }, index) =>
					expect.objectContaining({
						phase,
						content: [
							{ ...content[0], text: `§${2 + index}§ ${content[0].text}` },
							...content.slice(1),
						],
					}),
				),
			);
			if (variant === "replay") {
				assertIsolatedStores(root, host);
				return;
			}

			// Run the actual reducer on this session without an extra model round
			// trip, so the very next request exercises the host's /ctx-flush replay.
			const db = new Database(host.contextDbPath(), { fileMustExist: true });
			db.exec("PRAGMA busy_timeout=5000");
			const previousHarness = getHarness();
			_resetHarnessForTesting();
			let tag: number;
			try {
				setHarness("omp");
				const rows = db
					.prepare<[string, string], { tag_number: number }>(
						"SELECT tag_number FROM tags WHERE harness = 'omp' AND session_id = ? AND message_id LIKE ? AND type = 'message' ORDER BY tag_number",
					)
					.all(session, `%${entry.id}%`);
				expect(rows).toHaveLength(output.length);
				tag = rows[0].tag_number;
				const tool = createCtxReduceTool({ db });
				const result = await tool.execute(
					"drop-multipart",
					{ drop: String(tag) },
					undefined,
					undefined,
					{ sessionManager: { getSessionId: () => session } } as never,
				);
				expect(result.content).toEqual([
					{ type: "text", text: "1 tag stamped." },
				]);
				expect(host.countPendingOps(session)).toBe(1);
			} finally {
				_resetHarnessForTesting();
				if (previousHarness !== "opencode") setHarness(previousHarness);
				db.close();
			}
			await host.invokeExtensionCommand("ctx-flush");
			await host.sendPrompt(session, "1067 after flush");
			expect(host.requests()).toHaveLength(3);
			const replay = assistantItems(host.requests()[2].body.input);
			const placeholder = `[dropped §${tag}§]`;
			const texts = replay.flatMap(({ content }) =>
				content.map(({ text }) => text),
			);
			if (variant === "keep") {
				// The sibling prevents placeholder-only cleanup of the whole assistant.
				// Whether the host rebuilt the item or replayed it, the drop goes out
				// as one output_text, with no copy of either original part.
				expect(replay).toContainEqual(
					expect.objectContaining({
						content: [
							expect.objectContaining({
								type: "output_text",
								text: placeholder,
							}),
						],
					}),
				);
				expect(texts.filter((text) => text === placeholder)).toHaveLength(1);
				expect(texts.some((text) => text.endsWith(siblingText))).toBe(true);
			} else {
				// Dropping the only visible block leaves a placeholder-only row, which
				// existing cleanup removes in full before the request reaches the mock.
				expect(replay).toHaveLength(1);
				expect(texts).toEqual([expect.stringMatching(/^§\d+§ ok$/u)]);
				expect(JSON.stringify(host.requests()[2].body.input)).toContain(
					"1067 minimal first",
				);
			}
			const visible = texts.map((text) => text.replace(/^§\d+§ /u, ""));
			expect(visible).not.toContain("first");
			expect(visible).not.toContain("second");
			expect(visible).not.toContain("firstsecond");
			assertIsolatedStores(root, host);
		} finally {
			try {
				await host?.dispose();
			} finally {
				process.env.TMPDIR = tmp;
			}
		}
	}, 180_000);
}
