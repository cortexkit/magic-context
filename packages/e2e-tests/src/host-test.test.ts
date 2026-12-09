import { expect, test } from "bun:test";
import { EventEmitter } from "node:events";
import { PassThrough } from "node:stream";
import { observeHostExit } from "./host-exit";
import { runHostTest } from "./host-test";

const mark = "[e2e host runtime crash]";
const link = (attempt: number) => `https://bun.report/1.3.14/fake-${attempt}`;
const report = (attempt: number) => [
	"panic(main thread): Segmentation fault at address 0x0",
	"oh no: Bun has crashed. This indicates a bug in Bun, not your code.",
	` ${link(attempt)}`,
].join("\n");

class FakeChild extends EventEmitter {
	readonly stderr = new PassThrough();
	exitCode: number | null = null;
	signalCode: NodeJS.Signals | null = null;

	async crash(stderr: string) {
		this.signalCode = "SIGILL";
		this.emit("exit", this.exitCode, this.signalCode);
		// Like a real child, the exit event may arrive ahead of the final stderr data.
		await Promise.resolve();
		this.stderr.end(stderr);
		this.emit("close", this.exitCode, this.signalCode);
	}
}

function fixture() {
	const child = new FakeChild();
	const exit = observeHostExit(child, "OpenCode 1", "1.18.31");
	return { child, exit };
}

test("reruns one runtime crash after cleanup and emits a marked line", async () => {
	const lifecycle: string[] = [];
	const lines: string[] = [];
	let attempts = 0;
	const run = runHostTest("fresh fixture scenario", async () => {
		const attempt = ++attempts;
		const { child, exit } = fixture();
		lifecycle.push(`start ${attempt}`);
		try {
			if (attempt === 1) {
				// Simulate fetch observing a reset before the subprocess exit event arrives.
				await exit.transport(async () => {
					queueMicrotask(() => { void child.crash(`${"x".repeat(16_384)}\n${report(attempt)}`); });
					throw Object.assign(new Error("request disconnected"), { code: "ECONNRESET" });
				});
			}
		} finally {
			await Promise.resolve();
			lifecycle.push(`clean ${attempt}`);
		}
	}, (line) => { lines.push(line); });
	await run;
	expect(lifecycle).toEqual(["start 1", "clean 1", "start 2", "clean 2"]);
	expect(lines).toEqual([`${mark} fresh fixture scenario: OpenCode 1 1.18.31, signal=SIGILL, ${link(1)}; rerunning once from a fresh fixture`]);
});

test("two runtime crashes fail with both reports and no third attempt", async () => {
	let attempts = 0;
	const lines: string[] = [];
	const run = runHostTest("repeated crash", async () => {
		const { child, exit } = fixture();
		await child.crash(report(++attempts));
		await exit.closed;
	}, (line) => { lines.push(line); });
	await expect(run).rejects.toThrow(`${link(1)}\nSecond: OpenCode 1`);
	await expect(run).rejects.toThrow(link(2));
	expect(attempts).toBe(2);
	expect(lines).toHaveLength(2);
	expect(lines[1]).toContain("rerun crashed; not retrying again");
});

test("an assertion failure is kept and never rerun", async () => {
	let attempts = 0;
	const lines: string[] = [];
	const run = runHostTest("assertion scenario", async () => {
		attempts++;
		expect("broken response").toBe("expected response");
	}, (line) => { lines.push(line); });
	await expect(run).rejects.toThrow("expected response");
	expect(attempts).toBe(1);
	expect(lines).toEqual([]);
});

test("a signal without a runtime report fails once with bounded exit facts", async () => {
	let attempts = 0;
	const lines: string[] = [];
	const run = runHostTest("signal scenario", async () => {
		attempts++;
		const { child, exit } = fixture();
		await child.crash(`discard this prefix\n${"x".repeat(8192)}\nbad instruction`);
		const facts = await exit.closed;
		expect(Buffer.byteLength(facts.stderr)).toBe(8192);
		expect(facts.stderr).not.toContain("discard this prefix");
	}, (line) => { lines.push(line); });
	await expect(run).rejects.toThrow("exit code=null, signal=SIGILL, teardown started=false, signalled by harness=false");
	await expect(run).rejects.toThrow("bad instruction");
	expect(attempts).toBe(1);
	expect(lines).toEqual([]);
});

test("teardown before exit is recorded and does not retry an otherwise real report", async () => {
	let attempts = 0;
	await runHostTest("expected teardown", async () => {
		const { child, exit } = fixture();
		exit.beginTeardown();
		exit.markSignalled();
		await child.crash(report(++attempts));
		expect(await exit.closed).toMatchObject({ teardownStarted: true, signalledByHarness: true });
	});
	expect(attempts).toBe(1);
});
