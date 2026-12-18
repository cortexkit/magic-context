import { openTestDb } from "../../src/test-db";
/**
 * The provider rejection of edited latest-turn thinking, on a real OpenCode 2
 * host against a mock that enforces Anthropic's latest-turn rule from the
 * responses it emitted.
 *
 * The session carries an accepted-legacy omission (`binding_mismatch:<id>`) for
 * two assistants of its active tool loop. Replaying it omits their signed
 * thinking and the mock rejects the request with the provider's 400. OpenCode 2
 * reports that only through its session event stream, where Magic Context arms
 * recovery bound to the provider's latest turn, the tool loop. OpenCode 2.0.22
 * has no same-turn resubmission; its resume path is a new user-role message.
 * The provider still checks the tool loop before that message, so the resumed
 * request first restores the loop's original thinking. If the provider rejects
 * that too, the next resume removes it. An accepted newer turn unbinds recovery.
 */
import { Database } from "bun:sqlite";
import { expect, test } from "bun:test";
import { expectedOpenCode2Version } from "../../src/opencode2-runner/cli-resolution";
import { readFileSync, realpathSync } from "node:fs";
import { join } from "node:path";
import { OpenCode } from "@opencode/client";
import { MockProvider } from "../../src/mock-provider/server";
import {
	CLI,
	inspectOpenFiles,
	isolation,
	spawnOpencode2,
	waitForOpenCode2Observation,
	waitForPluginActive,
} from "../../src/opencode2-runner/spawn";
import { cleanupE2ETempDir } from "../../src/temp-dir";
import { writeSessionMetaField } from "../../src/session-meta-fields";

const MARKER = "ISSUE-630-OC2-RECOVERY";
const CONTINUE = "Continue.";
const CONTINUE_AFTER_REJECTION = "Continue after the second rejection.";
const bytes = (value: unknown) =>
	JSON.stringify(value, (key, item) => (key === "cache_control" ? undefined : item));
const thinking = (n: number) => ({
	type: "thinking",
	thinking: `Reason ${n}`,
	signature: `signed-${n}`,
});
const thinkingBlocks = (messages: unknown[]) =>
	messages
		.filter((message) => (message as { role: string }).role === "assistant")
		.flatMap((message) => {
			const content = (message as { content: unknown }).content;
			return Array.isArray(content) ? content : [];
		})
		.filter((block) => (block as { type?: string }).type === "thinking");

test.each([
	["restores the original thinking on resume", false],
	["removes thinking after the restored request is rejected", true],
] as const)("OC2 arms thinking recovery from its event stream and %s", async (_scenario, rejectRestore) => {
	const isolated = isolation();
	isolated.env.OPENCODE_DISABLE_MODELS_FETCH = "1";
	const mock = new MockProvider();
	const provider = await mock.start({
		thinkingScope: (body) =>
			Array.isArray(body.tools) &&
			(body.tools as Array<{ name?: string }>).some((tool) => tool.name === "shell") &&
			bytes(body.messages).includes(MARKER)
				? "oc2-recovery"
				: undefined,
	});
	mock.setDefault({ text: "fixture reply", usage: { input_tokens: 100, output_tokens: 10 } });
	const host = await spawnOpencode2({
		existingIsolation: isolated,
		existingMock: { mock, baseURL: provider.baseURL },
		providerID: "anthropic",
		defaultModelID: "mock-sonnet",
		modelContextLimit: 100_000,
		modelOutputLimit: 1024,
		compactionAuto: false,
		magicContextConfig: {
			protected_tokens: 4000,
			dreamer: { disable: true },
			memory: { enabled: false },
		},
	});
	const client = OpenCode.make({
		baseUrl: host.url,
		headers: { authorization: `Basic ${btoa(`opencode:${host.password}`)}` },
	});
	const contextDb = () => {
		const db = openTestDb(join(host.env.MAGIC_CONTEXT_STORAGE_DIR!, "context.db"));
		db.exec("PRAGMA busy_timeout = 10000");
		return db;
	};
	const target = (sessionID: string) => {
		const db = contextDb();
		try {
			return (
				db
					.query(
						"SELECT thinking_binding_recovery_target AS target FROM session_meta WHERE session_id = ?",
					)
					.get(sessionID) as { target: string } | null
			)?.target;
		} finally {
			db.close();
		}
	};
	try {
		const version = JSON.parse(
			readFileSync(join(realpathSync(CLI), "..", "..", "package.json"), "utf8"),
		).version;
		expect(version).toBe(expectedOpenCode2Version());
		const session = await client.session.create({
			title: "issue 630 recovery",
			location: { directory: host.cwd },
			model: { providerID: "anthropic", id: "mock-sonnet" },
		});
		await waitForPluginActive(client, host.cwd);
		const openDatabases = inspectOpenFiles(host.pid!, host.root, host.env).filter((path) =>
			/\.(?:db|sqlite)(?:-(?:wal|shm))?$/.test(path),
		);
		console.log(JSON.stringify({ cliVersion: version, hostPid: host.pid, root: host.root, openDatabases }));
		expect(openDatabases.length).toBeGreaterThan(0);
		expect(openDatabases.every((path) => path.startsWith(host.root))).toBe(true);

		let step = 0;
		let seeded: string[] = [];
		const originals = [thinking(1), thinking(2), thinking(3)];
		let rejectedRestore = false;
		mock.addMatcher((body) => {
			const messages = bytes(body.messages);
			if (!messages.includes(MARKER)) return null;
			if (!(body.tools as Array<{ name?: string }> | undefined)?.some((tool) => tool.name === "shell"))
				return null;
			// The oracle has already accepted the original bytes. Simulate a provider
			// that rejects the restored request anyway, without emitting a new turn.
			if (rejectRestore && !rejectedRestore && messages.includes(CONTINUE)) {
				rejectedRestore = true;
				return {
					error: {
						status: 400,
						type: "invalid_request_error",
						message: "messages.1.content.0: thinking or redacted_thinking blocks in the latest assistant message cannot be modified. These blocks must remain as they were in the original response.",
					},
				};
			}
			step++;
			const usage = { input_tokens: 100, output_tokens: 10 };
			if (step === 3) {
				// Two completed assistants of this tool loop now carry an accepted
				// legacy omission, as a session from before the active-turn rule would.
				const db = contextDb();
				try {
					seeded = (
						db
							.query(
								"SELECT tool_owner_message_id AS id FROM tags WHERE session_id = ? AND type = 'tool' ORDER BY tag_number",
							)
							.all(session.id) as Array<{ id: string }>
					)
						.map((row) => row.id)
						.slice(0, 2);
					writeSessionMetaField(
						db,
						session.id,
						"merged_reasoning_stripped_ids",
						JSON.stringify(seeded.map((id) => `binding_mismatch:${id}`)),
					);
				} finally {
					db.close();
				}
			}
			if (step <= 4)
				return {
					content: [
						originals[step - 1] ?? thinking(step),
						{
							type: "tool_use",
							id: `call-${step}`,
							name: "shell",
							input: { command: `printf step-${step}`, description: `Step ${step}` },
						},
					],
					stop_reason: "tool_use" as const,
					usage,
				};
			return { text: "Loop done", usage };
		});
		const loop = () =>
			mock.requests().filter((request) => bytes(request.body.messages).includes(MARKER));
		const violations = () => loop().map((request) => request.thinkingViolation !== undefined);
		const settle = () =>
			client.session.wait({ sessionID: session.id }, { signal: AbortSignal.timeout(60_000) });
		const prompt = `${MARKER} run the loop`;
		await client.session.prompt({ sessionID: session.id, text: prompt });
		await settle();

		// The fourth request replays the omission inside the active tool loop and
		// the provider rejects it; the host does not retry a 400 on its own.
		expect(seeded).toHaveLength(2);
		expect(step).toBe(3);
		expect(violations()).toEqual([
			false,
			false,
			false,
			true,
		]);
		const rejected = loop()[3]!.body.messages as unknown[];
		expect(bytes(thinkingBlocks(rejected))).toBe(bytes([thinking(3)]));

		// OpenCode 2 reports the failure only on its event stream; recovery is armed
		// there, bound to the provider's latest turn of the rejected request: the
		// tool loop, named by its first and last assistant message.
		const store = openTestDb(join(host.env.XDG_DATA_HOME!, "opencode", "opencode2.db"), {
			readonly: true,
		});
		let userID: string;
		try {
			userID = (
				store
					.query(
						"SELECT id FROM session_message WHERE session_id = ? AND type = 'user' ORDER BY seq",
					)
					.all(session.id) as Array<{ id: string }>
			).map((row) => row.id)[0]!;
		} finally {
			store.close();
		}
		const state = () => {
			const value = target(session.id) ?? "";
			return value.startsWith("latest_thinking_original_turn:")
				? (JSON.parse(value.slice("latest_thinking_original_turn:".length)) as Record<string, unknown>)
				: value;
		};
		// The host's event stream reaches the plugin on its own task, so the arm
		// can land just after the session reads idle: wait for it, briefly.
		const armed = await waitForOpenCode2Observation(host, "recovery to arm", () => {
			const current = state();
			return typeof current === "string" ? undefined : current;
		}, 10_000);
		console.log(JSON.stringify({ armed, userID }));
		expect(armed).toMatchObject({ stage: "armed", rejections: 1 });

		// OpenCode 2.0.22 has no same-turn resubmission: re-sending the rejected
		// turn's own user message is deduplicated by the inbox and reaches no
		// provider.
		await client.session.prompt({ sessionID: session.id, id: userID, text: prompt });
		await settle();
		expect(loop()).toHaveLength(4);
		expect(state()).toMatchObject({ stage: "armed", rejections: 1 });

		// The host's resume path is a new user-role message. The provider still
		// checks the tool loop before it, so the recovery stays bound to that turn.
		const resume = async (text: string) => {
			await client.session.synthetic({ sessionID: session.id, text, resume: true });
			await settle();
		};
		await resume(CONTINUE);
		const resumed = loop()[4]!.body.messages as unknown[];
		expect(bytes(resumed)).toContain(CONTINUE);
		expect(bytes(thinkingBlocks(resumed))).toBe(bytes(originals));
		expect(host.pluginLog()).toContain("restore applied to the bound turn");

		if (rejectRestore) {
			expect(rejectedRestore).toBe(true);
			expect(step).toBe(3);
			expect(violations()).toEqual([false, false, false, true, false]);
			const escalated = await waitForOpenCode2Observation(host, "recovery to escalate", () => {
				const current = state();
				return typeof current !== "string" && current.rejections === 2 ? current : undefined;
			}, 10_000);
			expect(escalated).toMatchObject({ stage: "remove", first: armed.first, last: armed.last });
			expect(host.pluginLog()).toContain("restoring -> remove");

			await resume(CONTINUE_AFTER_REJECTION);
			const retried = loop()[5]!.body.messages as unknown[];
			expect(bytes(retried)).toContain(CONTINUE_AFTER_REJECTION);
			expect(bytes(thinkingBlocks(retried))).toBe(bytes([]));
			expect(host.pluginLog()).toContain("removed thinking from the bound turn");
		} else {
			expect(host.pluginLog()).not.toContain("removed thinking from the bound turn");
		}
		const last = loop().at(-1)!.body.messages as unknown[];
		console.log(
			JSON.stringify({
				step,
				afterResume: state(),
				resumed: thinkingBlocks(resumed),
				last: thinkingBlocks(last),
				violations: violations(),
				rejectedRestore,
			}),
		);
		expect(step).toBe(5);
		expect(violations()).toEqual(rejectRestore
		? [false, false, false, true, false, false, false]
		: [false, false, false, true, false, false]);
		// The new turn's own signed thinking then replays unchanged, and its
		// acceptance unbinds the recovery. Without the second rejection, the old
		// turn's seeded omissions apply again once that turn is no longer protected.
		expect(bytes(thinkingBlocks(last))).toBe(bytes(rejectRestore ? [thinking(4)] : [thinking(3), thinking(4)]));
		expect(target(session.id) ?? "").toBe("");
		expect(host.pluginLog()).toContain("unbound because a newer turn was accepted");
		expect(host.pluginLog()).not.toContain("ANTHROPIC_LATEST_TURN_EDIT_UNSAFE");
		const after = inspectOpenFiles(host.pid!, host.root, host.env).filter((path) =>
			/\.(?:db|sqlite)(?:-(?:wal|shm))?$/.test(path),
		);
		expect(after.every((path) => path.startsWith(host.root))).toBe(true);
		console.log(
			JSON.stringify({
				requests: loop().length,
				violations: violations(),
				armedFor: userID,
				openDatabases: after,
			}),
		);
	} catch (error) {
		console.error(host.stderr().slice(-3000), host.pluginLog().slice(-5000));
		throw error;
	} finally {
		await host.stop();
		cleanupE2ETempDir(isolated.root);
	}
}, 180_000);
