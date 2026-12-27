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
import { createCtxReduceTool } from "../../pi-plugin/src/tools/ctx-reduce";
import {
	_resetHarnessForTesting,
	getHarness,
	setHarness,
} from "../../plugin/src/shared/harness";
import { Database } from "../../plugin/src/shared/sqlite";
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
				// Each visible piece has a number of its own, and the stored item holds
				// all pieces in one text. No single number stands for the item, so the
				// same model gets it back as it was.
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

// What Magic Context does to such a reply later, on the real host: reasoning
// clearing, a drop of a visible block (the agent's ctx_reduce), old-text
// compression, and a drop and a clear in either order. Each one must reach
// the stored copy the host replays: every later request is sent, and none
// carries the cleared reasoning, the dropped or compressed text, or the
// notation the model copied. Reasoning clearing empties the thinking blocks
// in place before the pass mirrors its text edits into the stored copy, so a
// drop or compression in a pass that also clears is the case that differs
// from a pass that keeps the reasoning.
const RR = [
	"Reason one for the rewrite check.",
	"Reason two for the rewrite check.",
	"Reason three for the rewrite check.",
];
const VV = [
	// At least 100 characters, so old-text compression takes it.
	"The first visible paragraph is really just a very simple and basically plain test of the stored copy, and it is actually quite long.",
	"Second visible paragraph.",
	"Third visible paragraph.",
];
const rewriteReply = `<thinking>${RR[0]}</thinking>§1001§ ${VV[0]}<thinking>${RR[1]}</thinking>\n§102§ ${VV[1]}<thinking>${RR[2]}</thinking>§1003§ ${VV[2]}`;
const REMOVED = [...RR, "<thinking>", "</thinking>", "§1001§", "§102§", "§1003§"];

type Step = "clear" | "drop" | "compress";
const rewriteCases: {
	name: string;
	clearFromStart: boolean;
	compress: boolean;
	steps: Step[];
}[] = [
	{ name: "reasoning cleared", clearFromStart: true, compress: false, steps: ["clear"] },
	{
		name: "first visible block dropped, reasoning kept",
		clearFromStart: false,
		compress: false,
		steps: ["drop"],
	},
	{
		name: "first visible block dropped, reasoning cleared",
		clearFromStart: true,
		compress: false,
		steps: ["drop"],
	},
	{
		name: "old text compressed, reasoning kept",
		clearFromStart: false,
		compress: true,
		steps: ["compress"],
	},
	{
		name: "old text compressed, reasoning cleared",
		clearFromStart: true,
		compress: true,
		steps: ["compress"],
	},
	{
		name: "a drop, then reasoning cleared",
		clearFromStart: false,
		compress: false,
		steps: ["drop", "clear"],
	},
	{
		name: "reasoning cleared, then a drop",
		clearFromStart: true,
		compress: false,
		steps: ["clear", "drop"],
	},
];

/** Every request-check refusal the plugin logged under `root`. */
function refusalLines(root: string): string[] {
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
					const at = line.indexOf("comparison=");
					if (at !== -1) lines.push(line.slice(Math.max(0, at - 200), at + 300));
				}
		}
	};
	walk(root);
	return lines;
}

/** Stamp one tag with the real ctx_reduce tool, against the host's own store. */
async function reduceTag(host: PiTestHarness, session: string, tag: number) {
	const db = new Database(host.contextDbPath(), { fileMustExist: true });
	db.exec("PRAGMA busy_timeout=5000");
	const previousHarness = getHarness();
	_resetHarnessForTesting();
	try {
		setHarness("omp");
		const result = await createCtxReduceTool({ db }).execute(
			"omp-lifted-drop",
			{ drop: String(tag) },
			undefined,
			undefined,
			{ sessionManager: { getSessionId: () => session } } as never,
		);
		expect(JSON.stringify(result.content)).toContain("1 tag stamped");
	} finally {
		_resetHarnessForTesting();
		if (previousHarness !== "opencode") setHarness(previousHarness);
		db.close();
	}
}

/** The tag of a text part of a stored message, by its ordinal among the text parts. */
function textPartTag(host: PiTestHarness, session: string, entryId: string, part: number) {
	const db = new Database(host.contextDbPath(), { fileMustExist: true });
	try {
		db.exec("PRAGMA busy_timeout=5000");
		const row = db
			.prepare<[string, string], { tag_number: number }>(
				"SELECT tag_number FROM tags WHERE harness = 'omp' AND session_id = ? AND message_id = ?",
			)
			.get(session, `${entryId}:p${part}`);
		if (!row) throw new Error(`no tag for ${entryId}:p${part}`);
		return row.tag_number;
	} finally {
		db.close();
	}
}

for (const scenario of rewriteCases)
	test(`OMP lifted reasoning with hook-rewritten text, later rewritten: ${scenario.name}`, async () => {
		const tmp = process.env.TMPDIR!;
		const root = join(
			realpathSync(tmp),
			"magic-context",
			`omp-lifted-rewrite-${rewriteCases.indexOf(scenario)}`,
		);
		mkdirSync(root, { recursive: true });
		process.env.TMPDIR = root;
		// The harness writes this object to the host's config at every start,
		// so a change to it before a restart is the host's next config.
		const config: Record<string, unknown> = {
			compaction: { enabled: true },
			protected_tags: 1,
			execute_threshold_percentage: 95,
			dreamer: { disable: true },
			compressor: { enabled: false },
			...(scenario.clearFromStart ? { keep_reasoning_tokens: 0 } : {}),
			...(scenario.compress
				? { caveman_text_compression: { enabled: true, min_chars: 100 } }
				: {}),
		};
		let host: PiTestHarness | undefined;
		try {
			host = await PiTestHarness.create({
				host: "omp",
				ompMockApi: "openai-responses",
				magicContextConfig: config,
			});
			const session = await host.createSession();
			assertIsolatedStores(root, host);
			host.mock.enqueue({
				openaiOutput: [message(rewriteReply)],
				usage: { input_tokens: 100, output_tokens: 10 },
			});
			await host.sendPrompt(session, "rewrite first");
			const state = await host.getState();
			const entry = readFileSync(state.sessionFile!, "utf8")
				.trim()
				.split("\n")
				.map((line) => JSON.parse(line))
				.find(
					(value) =>
						value.type === "message" && value.message.role === "assistant",
				);
			const texts = entry.message.content.filter(
				(block: { type: string }) => block.type === "text",
			);
			if (texts.every((block: object) => "textSignature" in block)) {
				console.info("host without assistant_message: shape does not arise");
				return;
			}
			expect(texts.map((block: { text: string }) => block.text)).toEqual(VV);

			let dropped: string | undefined;
			let compressed = false;
			let cleared = false;
			const sendAndCheck = async (label: string) => {
				const before = host!.requests().length;
				await host!.sendPrompt(session, label);
				if (host!.requests().length === before)
					throw new Error(
						`${label} was not sent: ${JSON.stringify(refusalLines(root).slice(-2))}`,
					);
				const reply = (host!.requests().at(-1)!.body.input as any[]).find(
					(item) => item.type === "message" && item.role === "assistant",
				);
				const parts: string[] = reply.content.map((part: any) => part.text);
				const text = parts.join("");
				// Before the first step an execute pass may already have cleared or
				// compressed on its own; only sending is checked there.
				if (dropped === undefined && !compressed && !cleared) return;
				for (const removed of REMOVED) expect(text, label).not.toContain(removed);
				// A reply rebuilt from its blocks carries the labels tagging adds.
				const visible = text.replace(/§\d+§ /gu, "");
				if (dropped !== undefined) {
					expect(parts, label).toContain(dropped);
					expect(visible, label).toBe(`${dropped}${VV[1]}${VV[2]}`);
				} else if (compressed) {
					expect(visible, label).not.toContain(VV[0]);
					expect(visible.endsWith(`${VV[1]}${VV[2]}`), label).toBe(true);
					expect(visible.length, label).toBeLessThan(VV.join("").length);
				} else expect(visible, label).toBe(VV.join(""));
			};
			await sendAndCheck("rewrite second");
			await sendAndCheck("rewrite third");

			for (const step of scenario.steps) {
				if (step === "drop") {
					const tag = textPartTag(host, session, entry.id, 0);
					await reduceTag(host, session, tag);
					dropped = `[dropped §${tag}§]`;
				}
				if (step === "clear" && config.keep_reasoning_tokens === undefined) {
					config.keep_reasoning_tokens = 0;
					await host.restart();
					assertIsolatedStores(root, host);
				}
				await host.invokeExtensionCommand("ctx-flush");
				if (step === "compress") compressed = true;
				// Every flush clears what the reasoning budget no longer keeps.
				cleared ||= config.keep_reasoning_tokens === 0;
				for (let turn = 1; turn <= 3; turn++)
					await sendAndCheck(`rewrite after ${step} ${turn}`);
			}
			assertIsolatedStores(root, host);

			await host.restart();
			assertIsolatedStores(root, host);
			for (let turn = 1; turn <= 2; turn++)
				await sendAndCheck(`rewrite after restart ${turn}`);
			assertIsolatedStores(root, host);
		} finally {
			await host?.dispose();
			process.env.TMPDIR = tmp;
		}
	}, 600_000);
