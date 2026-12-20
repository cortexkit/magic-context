import { AsyncLocalStorage } from "node:async_hooks";
import type { ChildProcess } from "node:child_process";

const STDERR_BYTES = 8192;
const BUN_CRASH_LINE = "oh no: Bun has crashed. This indicates a bug in Bun, not your code.";

export interface HostExit {
	readonly kind: string;
	readonly version: string;
	readonly code: number | null;
	readonly signal: NodeJS.Signals | null;
	readonly teardownStarted: boolean;
	readonly signalledByHarness: boolean;
	readonly stderr: string;
}

export function isHostRuntimeCrash(exit: HostExit): boolean {
	// An exit status alone cannot distinguish a runtime panic from a test or plugin failure.
	return (
		!exit.teardownStarted &&
		!exit.signalledByHarness &&
		(exit.signal !== null || (exit.code !== null && exit.code !== 0)) &&
		exit.stderr.split(/\r?\n/).includes(BUN_CRASH_LINE) &&
		(/^panic\([^\r\n]*\):/m.test(exit.stderr) ||
			// Bun 1.4 can omit the thread name. A bare `panic:` line alone
			// isn't evidence of a runtime crash, so match the native fault,
			// its OS signal and the accompanying report together.
			(exit.signal === "SIGSEGV" &&
				/^panic: Segmentation fault at address 0x[\da-fA-F]+$/m.test(exit.stderr) &&
				/^\s*https:\/\/bun\.report\/\d+\.\d+\.\d+\/\S+\s*$/m.test(exit.stderr)))
	);
}

export function bunReportLink(exit: HostExit): string {
	return exit.stderr.match(/^\s*(https:\/\/bun\.report\/[^\s]+)\s*$/m)?.[1] ?? "(no bun.report link)";
}

export class HostExitedError extends Error {
	constructor(readonly exit: HostExit, cause?: unknown) {
		const classification = isHostRuntimeCrash(exit) ? ` (host runtime crash: ${bunReportLink(exit)})` : "";
		super(
			`${exit.kind} ${exit.version} exited while the test still needed it${classification}: ` +
				`exit code=${exit.code}, signal=${exit.signal}, teardown started=${exit.teardownStarted}, ` +
				`signalled by harness=${exit.signalledByHarness}\nstderr tail:\n${exit.stderr || "(empty)"}`,
			{ cause },
		);
		this.name = "HostExitedError";
	}
}

const attemptExits = new AsyncLocalStorage<HostExit[]>();

export async function collectAttemptExits(attempt: () => Promise<unknown>): Promise<void> {
	const exits: HostExit[] = [];
	try {
		await attemptExits.run(exits, attempt);
	} catch (error) {
		if (!(error instanceof HostExitedError)) {
			for (const exit of exits) console.error(new HostExitedError(exit).message);
		}
		throw error;
	}
	// An exit also fails a nominally successful callback, but never replaces an
	// assertion or timeout already thrown by the callback.
	if (exits[0]) throw new HostExitedError(exits[0]);
}

type ObservedChild = Pick<ChildProcess, "stderr" | "exitCode" | "signalCode"> & {
	once(event: "exit" | "close", listener: (code: number | null, signal: NodeJS.Signals | null) => void): unknown;
};

export function observeHostExit(child: ObservedChild, kind: string, version: string) {
	const exits = attemptExits.getStore();
	let tail = Buffer.alloc(0);
	let teardownStarted = false;
	let signalledByHarness = false;
	let exitFlags: Pick<HostExit, "teardownStarted" | "signalledByHarness"> | undefined;
	let result: HostExit | undefined;
	const ended = () => child.exitCode !== null || child.signalCode !== null;
	const flags = () => ({ teardownStarted, signalledByHarness });
	child.stderr?.on("data", (chunk: Buffer) => {
		// Keep only the tail, even if a single write exceeds the cap.
		tail = chunk.length >= STDERR_BYTES
			? Buffer.from(chunk.subarray(-STDERR_BYTES))
			: Buffer.concat([tail.subarray(-(STDERR_BYTES - chunk.length)), chunk]);
	});
	child.once("exit", () => { exitFlags = flags(); });
	const closed = new Promise<HostExit>((resolve) => {
		// `exit` may precede the final stderr chunk; `close` follows pipe drainage.
		child.once("close", (code, signal) => {
			result = { kind, version, code, signal, ...(exitFlags ?? flags()), stderr: tail.toString() };
			if (!result.teardownStarted && !result.signalledByHarness) {
				// Tests that use the host from a fixture hook still get the exit facts,
				// even if a transport helper obscures the original disconnect.
				if (exits) exits.push(result);
				else console.error(new HostExitedError(result).message);
			}
			resolve(result);
		});
	});
	async function failure(cause?: unknown): Promise<HostExitedError | undefined> {
		if (!result && !ended() && !exitFlags) return;
		const exit = await closed;
		if (!exit.teardownStarted && !exit.signalledByHarness) return new HostExitedError(exit, cause);
	}
	async function confirmExit(cause?: unknown): Promise<HostExitedError | undefined> {
		let timer: ReturnType<typeof setTimeout> | undefined;
		try {
			await Promise.race([closed, new Promise<void>((done) => { timer = setTimeout(done, 2000); })]);
			return await failure(cause);
		} finally {
			clearTimeout(timer);
		}
	}
	async function transport<T>(request: () => Promise<T>): Promise<T> {
		const previousExit = await failure();
		if (previousExit) throw previousExit;
		try {
			return await request();
		} catch (error) {
			// A broken connection can wake fetch before the OS delivers the child
			// exit. Wait briefly for that event only on transport failures, never on
			// a caller's timeout, cancellation, or assertion.
			if (error instanceof Error && /^(ECONNRESET|ECONNREFUSED|ERR_SOCKET_CLOSED|EPIPE|ConnectionClosed|FailedToOpenSocket)$/.test(String((error as NodeJS.ErrnoException).code))) {
				throw (await confirmExit(error)) ?? error;
			}
			throw error;
		}
	}
	return {
		closed,
		inTestAttempt: exits !== undefined,
		stderr: () => tail.toString(),
		beginTeardown() { if (!ended() && !exitFlags) teardownStarted = true; },
		markSignalled() { if (!ended() && !exitFlags) signalledByHarness = true; },
		failure,
		confirmExit,
		transport,
		fetch: (input: RequestInfo | URL, init?: RequestInit) => transport(() => {
			// Preserve the OpenCode SDK's default: long prompts use the scenario's
			// deadline rather than Bun fetch's idle timeout.
			if (input instanceof Request) (input as Request & { timeout: false }).timeout = false;
			return fetch(input, init);
		}),
	};
}
