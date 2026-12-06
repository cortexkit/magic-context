import { test } from "bun:test";
import { bunReportLink, collectAttemptExits, HostExitedError, isHostRuntimeCrash } from "./host-exit";

const MARKER = "[e2e host runtime crash]";
let reruns = 0;

function warn(message: string): void {
	console.error(message);
	if (process.env.GITHUB_ACTIONS === "true") {
		console.log(`::warning::${message.replaceAll("%", "%25").replaceAll("\r", "%0D").replaceAll("\n", "%0A")}`);
	}
}

export function reportHostRuntimeReruns(): void {
	const summary = `[e2e] Tests rerun for host runtime crashes: ${reruns}`;
	if (reruns > 0) warn(summary);
	else console.log(summary);
}

export async function runHostTest(name: string, attempt: () => Promise<unknown>, log: (message: string, retry: boolean) => void = warn): Promise<void> {
	const logCrash = (error: HostExitedError, retry: boolean) => {
		const { exit } = error;
		const action = retry ? "rerunning once from a fresh fixture" : "rerun crashed; not retrying again";
		log(`${MARKER} ${name}: ${exit.kind} ${exit.version}, signal=${exit.signal}, ${bunReportLink(exit)}; ${action}`, retry);
	};
	let first: HostExitedError;
	try {
		await collectAttemptExits(attempt);
		return;
	} catch (error) {
		if (!(error instanceof HostExitedError) || !isHostRuntimeCrash(error.exit)) throw error;
		first = error;
		logCrash(first, true);
	}
	// Retrying once lets a transient host fault recover without hiding a recurring
	// crash. Waiting for the callback to reject also waits for its finally blocks.
	try {
		await collectAttemptExits(attempt);
	} catch (error) {
		if (error instanceof HostExitedError && isHostRuntimeCrash(error.exit)) {
			logCrash(error, false);
			throw new AggregateError([first, error], `Both attempts had a host runtime crash:\nFirst: ${first.message}\nSecond: ${error.message}`);
		}
		throw error;
	}
}

function withTimeout(name: string, attempt: () => Promise<unknown>, timeout: number): Promise<unknown> {
	let timer: ReturnType<typeof setTimeout>;
	const deadline = new Promise<never>((_, reject) => {
		timer = setTimeout(() => reject(new Error(`${name}: timed out after ${timeout} ms`)), timeout);
	});
	return Promise.race([deadline, Promise.resolve().then(attempt)]).finally(() => clearTimeout(timer));
}

/** Use only for callbacks that own their entire fixture, including cleanup. */
export function hostTest(name: string, attempt: () => Promise<unknown>, timeout: number, register: typeof test = test): void {
	// Each attempt has its own deadline; Bun's watchdog also leaves room to log
	// the first crash before the next attempt's clock starts.
	register(name, () => runHostTest(name, () => withTimeout(name, attempt, timeout), (line, retry) => {
		if (retry) reruns++;
		warn(line);
	}), 2 * timeout + 1000);
}

hostTest.skipIf = (skip: boolean) => (name: string, attempt: () => Promise<unknown>, timeout: number) => {
	hostTest(name, attempt, timeout, test.skipIf(skip));
};
