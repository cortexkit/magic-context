import { describe, expect, it, mock } from "bun:test";
import { teardownChildSession } from "@magic-context/core/shared/child-session-teardown";
import type { SubagentRunner } from "@magic-context/core/shared/subagent-runner";
import { createPiHistorianClient } from "./pi-recomp-client-shared";

function makeClient(maxOutputTokens?: number) {
	const run = mock(async (_options: Record<string, unknown>) => ({
		ok: true as const,
		assistantText: "historian output",
	}));
	const client = createPiHistorianClient({
		runner: { run } as unknown as SubagentRunner,
		model: "provider/model",
		systemPrompt: "system",
		maxOutputTokens,
		directory: "/tmp/project",
		accountingSessionId: "session-1",
		notify: () => {},
	});
	return { client, run };
}

function makeClientWith(run: unknown) {
	return createPiHistorianClient({
		runner: { run } as unknown as SubagentRunner,
		model: "provider/model",
		systemPrompt: "system",
		directory: "/tmp/project",
		accountingSessionId: "session-1",
		notify: () => {},
	});
}

function deferred<T = void>() {
	let resolve!: (value: T) => void;
	const promise = new Promise<T>((done) => {
		resolve = done;
	});
	return { promise, resolve };
}

async function prompt(client: ReturnType<typeof createPiHistorianClient>) {
	const session = await client.session.create();
	await client.session.prompt({
		path: { id: session.id },
		body: { parts: [{ type: "text", text: "summarize this history" }] },
	});
}

describe("Pi recomp historian output cap", () => {
	it("passes the configured cap to the subagent runner", async () => {
		const { client, run } = makeClient(65_536);

		await prompt(client);

		expect(run).toHaveBeenCalledTimes(1);
		expect(run.mock.calls[0]?.[0].maxOutputTokens).toBe(65_536);
	});

	it("leaves the cap unset when historian.maxTokens is unset", async () => {
		const { client, run } = makeClient();

		await prompt(client);

		expect(run).toHaveBeenCalledTimes(1);
		expect(run.mock.calls[0]?.[0].maxOutputTokens).toBeUndefined();
	});
});

it("forwards per-call tail admission through Pi recomp without changing prompt bytes", async () => {
	const { client, run } = makeClient();
	const session = await client.session.create();
	for (const cacheTail of ["skip", "write"] as const) {
		await client.session.prompt({
			path: { id: session.id },
			cacheTail,
			body: { parts: [{ type: "text", text: "same prompt" }] },
		});
	}
	expect(run.mock.calls.map(([options]) => options.cacheTail)).toEqual([
		"skip",
		"write",
	]);
	expect(run.mock.calls.map(([options]) => options.userMessage)).toEqual([
		"same prompt",
		"same prompt",
	]);
});

describe("Pi recomp session abort and teardown", () => {
	function makeHangingClient() {
		const runStarted: Array<() => void> = [];
		const started = new Promise<void>((resolve) => runStarted.push(resolve));
		const run = mock(
			(options: { signal?: AbortSignal }) =>
				new Promise((resolve) => {
					runStarted[0]?.();
					options.signal?.addEventListener("abort", () =>
						resolve({ ok: false, reason: "aborted", error: "aborted" }),
					);
				}),
		);
		return { client: makeClientWith(run), run, started };
	}

	it("forwards the per-call signal to the runner", async () => {
		const { client, run, started } = makeHangingClient();
		const session = await client.session.create();
		const controller = new AbortController();
		const pending = client.session.prompt({
			path: { id: session.id },
			signal: controller.signal,
			body: { parts: [{ type: "text", text: "summarize" }] },
		});
		await started;
		controller.abort();
		await expect(pending).rejects.toThrow("aborted");
		const forwarded = run.mock.calls[0]?.[0].signal;
		expect(forwarded?.aborted).toBe(true);
	});

	it("session.abort stops the running child and waits for it to settle", async () => {
		const settle = deferred();
		let settled = false;
		const run = mock(
			(options: { signal?: AbortSignal }) =>
				new Promise((resolve) => {
					options.signal?.addEventListener("abort", () => {
						void settle.promise.then(() => {
							settled = true;
							resolve({ ok: false, reason: "aborted", error: "aborted" });
						});
					});
				}),
		);
		const client = makeClientWith(run);
		const session = await client.session.create();
		const pending = client.session
			.prompt({
				path: { id: session.id },
				body: { parts: [{ type: "text", text: "summarize" }] },
			})
			.catch((error: unknown) => error);
		await Promise.resolve();
		let abortReturned = false;
		const aborting = client.session
			.abort({ path: { id: session.id } })
			.then(() => {
				abortReturned = true;
			});
		// One microtask: an abort that returned early would have run its .then by now.
		await Promise.resolve();
		expect(run.mock.calls[0]?.[0].signal?.aborted).toBe(true);
		expect(abortReturned).toBe(false);
		settle.resolve();
		await aborting;
		expect(settled).toBe(true);
		expect(await pending).toBeInstanceOf(Error);
		await expect(
			client.session.abort({ path: { id: "missing" } }),
		).resolves.toEqual({});
	});

	function gatedClient() {
		const gates: Array<ReturnType<typeof deferred<unknown>>> = [];
		const run = mock(() => {
			const gate = deferred<unknown>();
			gates.push(gate);
			return gate.promise;
		});
		return { client: makeClientWith(run), gates };
	}
	const late = { ok: true, assistantText: "late summary" };
	const startPrompt = (
		client: ReturnType<typeof makeClientWith>,
		id: string,
	): Promise<unknown> =>
		client.session.prompt({
			path: { id },
			body: { parts: [{ type: "text", text: "summarize" }] },
		});
	const messagesOf = async (
		client: ReturnType<typeof makeClientWith>,
		id: string,
	) => (await client.session.messages({ path: { id } })).data;

	it("archiving a running session evicts it and a late result cannot restore it", async () => {
		const { client, gates } = gatedClient();
		const session = await client.session.create();
		const pending = startPrompt(client, session.id);
		await Promise.resolve();
		await teardownChildSession({
			client: client as never,
			sessionId: session.id,
			promptSettled: false,
			privacySensitive: true,
			context: "[test]",
			log: () => {},
		});
		gates[0]?.resolve(late);
		await pending;
		expect(await messagesOf(client, session.id)).toEqual([]);
	});

	it("a late result after delete does not recreate the session", async () => {
		const { client, gates } = gatedClient();
		const session = await client.session.create();
		const pending = startPrompt(client, session.id);
		await Promise.resolve();
		await client.session.delete({ path: { id: session.id } });
		gates[0]?.resolve(late);
		await pending;
		expect(await messagesOf(client, session.id)).toEqual([]);
	});

	it("only the newest of two overlapping runs stores its reply", async () => {
		const { client, gates } = gatedClient();
		const session = await client.session.create();
		const older = startPrompt(client, session.id);
		const newer = startPrompt(client, session.id);
		await Promise.resolve();
		gates[1]?.resolve({ ok: true, assistantText: "newer" });
		await newer;
		gates[0]?.resolve({ ok: true, assistantText: "older" });
		await older;
		expect(JSON.stringify(await messagesOf(client, session.id))).toContain(
			'"newer"',
		);
		expect(JSON.stringify(await messagesOf(client, session.id))).not.toContain(
			'"older"',
		);
	});
});
