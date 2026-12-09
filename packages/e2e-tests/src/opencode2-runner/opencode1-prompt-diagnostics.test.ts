import { expect, spyOn, test } from "bun:test";
import { spawn } from "node:child_process";
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import { MockProvider } from "../mock-provider/server";
import { cleanupE2ETempDir, createE2ETempDir } from "../temp-dir";
import { withOpenCode1PromptDiagnostics } from "./opencode1-prompt-diagnostics";

const STAND_IN = `
const { createServer } = require("node:net");
const server = createServer((socket) => {
	socket.on("error", () => {});
	socket.once("data", async (bytes) => {
		if (bytes.toString().startsWith("GET /global/health ")) {
			if (process.env.MODE === "reset-before-exit") {
				console.log("health probe reached listener");
				return;
			}
			if (process.env.MODE === "unanswered-health") return;
			socket.end("HTTP/1.1 200 OK\\r\\nContent-Length: 0\\r\\nConnection: close\\r\\n\\r\\n");
			return;
		}
		if (process.env.MODE === "before-model" || process.env.MODE === "unanswered-health") {
			socket.destroy();
			return;
		}
		const response = await fetch(process.env.MOCK_URL + "/messages", {
			method: "POST",
			headers: { "content-type": "application/json" },
			body: JSON.stringify({ stream: true, messages: [{ role: "user", content: "prompt" }] }),
		});
		if (!response.ok) throw new Error("stand-in model request failed");
		if (process.env.MODE === "reset-before-exit") {
			socket.destroy();
			return;
		}
		if (process.env.MODE === "kill") {
			console.log("prompt pending after model request");
			return;
		}
		await response.text();
		socket.destroy();
	});
});
server.listen(0, "127.0.0.1", () => console.log("listening " + server.address().port));
`;

async function until<T>(read: () => T | undefined): Promise<T> {
	const deadline = performance.now() + 4_000;
	while (performance.now() < deadline) {
		const value = read();
		if (value !== undefined) return value;
		await Bun.sleep(10);
	}
	throw new Error("stand-in host did not reach the expected state");
}

async function diagnose(mode: "kill" | "reset-before-exit" | "close" | "before-model" | "unanswered-health") {
	const root = createE2ETempDir("prompt-diagnostics-");
	const pluginLogPath = join(root, "plugin.log");
	writeFileSync(pluginLogPath, `plugin log start\n${"old log line\n".repeat(2_000)}plugin log end\n`);
	const mock = new MockProvider();
	const release = Promise.withResolvers<void>();
	const { baseURL } = await mock.start();
	mock.setDefault({
		text: "mock answer",
		usage: { input_tokens: 1, output_tokens: 1 },
		...(mode === "kill" || mode === "reset-before-exit" ? { streamHoldUntil: release.promise } : {}),
	});
	const child = spawn(process.execPath, ["-e", STAND_IN], {
		cwd: root,
		env: { HOME: root, MODE: mode, MOCK_URL: baseURL },
		stdio: ["ignore", "pipe", "pipe"],
	});
	const pid = child.pid;
	const closed = new Promise<void>((resolve) => child.once("close", () => resolve()));
	const watchingExit = Promise.withResolvers<void>();
	const probeReachedListener = Promise.withResolvers<void>();
	child.on("newListener", (event) => {
		if (event === "exit") watchingExit.resolve();
	});
	let stdout = "";
	let stderr = "";
	child.stdout.on("data", (bytes: Buffer) => {
		stdout += bytes.toString();
		if (stdout.includes("health probe reached listener")) probeReachedListener.resolve();
	});
	child.stderr.on("data", (bytes: Buffer) => { stderr += bytes.toString(); });
	child.on("error", (error) => { stderr += String(error); });
	const output = spyOn(console, "error").mockImplementation(() => {});
	try {
		expect(pid).toBeGreaterThan(0);
		// A request from before this prompt must not appear in the verdict.
		const earlier = await fetch(`${baseURL}/messages`, {
			method: "POST",
			body: JSON.stringify({ messages: [{ role: "user", content: "earlier" }] }),
		});
		await earlier.text();
		expect(mock.requestCount()).toBe(1);
		const port = await until(() => /listening (\d+)/.exec(stdout)?.[1]);
		const url = `http://127.0.0.1:${port}`;
		let attempts = 0;
		let original: unknown;
		let earlyProbe = false;
		let killRequested = false;
		const pending = withOpenCode1PromptDiagnostics(async () => {
			attempts++;
			try {
				return await fetch(`${url}/prompt`, { method: "POST", signal: AbortSignal.timeout(6_000) });
			} catch (error) {
				original = error;
				throw error;
			}
		}, {
			child,
			get url() {
				if (mode === "reset-before-exit" && !killRequested) earlyProbe = true;
				return url;
			},
			pluginLogPath,
			stdout: () => stdout,
			stderr: () => stderr,
		}, mock);
		// Install the rejection handler before waiting for the child's marker.
		const result = pending.then(() => ({ ok: true as const }), (error: unknown) => ({ ok: false as const, error }));
		if (mode === "kill") {
			await until(() => stdout.includes("prompt pending after model request") ? true : undefined);
		} else if (mode === "reset-before-exit") {
			// Close the prompt socket first, as process teardown can do. If the
			// probe starts while the listener is still up, let it connect before killing the host.
			await watchingExit.promise;
			if (earlyProbe) await probeReachedListener.promise;
		}
		if (mode === "kill" || mode === "reset-before-exit") {
			killRequested = true;
			expect(child.pid).toBe(pid);
			expect(child.kill("SIGKILL")).toBe(true);
		}
		const rejected = await result;
		if (rejected.ok) throw new Error("blocking prompt unexpectedly succeeded");
		expect(original).toBeInstanceOf(Error);
		expect(original).toHaveProperty("code", "ECONNRESET");
		expect(rejected.error).toBe(original);
		expect(attempts).toBe(1);
		expect(output).toHaveBeenCalledTimes(1);
		const message = String(output.mock.calls[0]![0]);
		const summary = message.split("\n")[0]!;
		console.log(summary);
		expect(message).toContain(`pid=${pid} url=${url}`);
		expect(message).toContain("stdout tail:\nlistening");
		expect(message).toContain("stderr tail:\n(empty)");
		expect(message).toContain("plugin log end");
		expect(message).not.toContain("plugin log start");
		const details = /SDK call rejected after (\d+) ms\. Provider requests before rejection: (.*)/.exec(message);
		expect(details).not.toBeNull();
		return { summary, message, steps: JSON.parse(details![2]!) as unknown[] };
	} finally {
		output.mockRestore();
		if (child.pid === pid && child.exitCode === null && child.signalCode === null) child.kill("SIGKILL");
		await closed;
		release.resolve();
		await mock.stop();
		cleanupE2ETempDir(root);
	}
}

test("reports a signal when the owned host dies with a blocking prompt pending", async () => {
	const { summary, message, steps } = await diagnose("kill");
	expect(summary).toContain("host exited (signal SIGKILL); fresh connection refused; 1 model request reached the mock");
	expect(message).toContain("exitCode=null signalCode=SIGKILL");
	expect(steps).toEqual([{ arrivalMs: expect.any(Number), path: "/messages", reply: expect.any(String) }]);
	// The mock may observe the child socket's cancellation before or after
	// the prompt caller observes its own reset. Neither is a full reply.
	const reply = (steps[0] as { reply: string }).reply;
	expect(["reply not fully sent", "cancelled by the client"]).toContain(reply);
	if (reply === "cancelled by the client") expect(summary).toContain("model step 1 cancelled by the client");
}, 12_000);

test("waits for exit before probing when the prompt socket resets first", async () => {
	const { summary } = await diagnose("reset-before-exit");
	expect(summary).toContain("host exited (signal SIGKILL); fresh connection refused; 1 model request reached the mock");
}, 12_000);

test("reports a live host and a fresh response when only the prompt socket closes", async () => {
	const { summary, steps } = await diagnose("close");
	expect(summary).toContain("host still running after 2 s; fresh connection answered (HTTP 200); 1 model request reached the mock");
	expect(steps).toEqual([{ arrivalMs: expect.any(Number), path: "/messages", reply: "reply fully sent" }]);
}, 12_000);

test("reports zero provider steps when the prompt never reaches the mock", async () => {
	const { summary, steps } = await diagnose("before-model");
	expect(summary).toContain("host still running after 2 s; fresh connection answered (HTTP 200); no model request reached the mock");
	expect(steps).toEqual([]);
}, 12_000);

test("distinguishes a fresh TCP connection without an HTTP answer from refusal", async () => {
	const { summary } = await diagnose("unanswered-health");
	expect(summary).toContain("host still running after 2 s; fresh connection connected but no answer (2 s timeout)");
}, 12_000);
