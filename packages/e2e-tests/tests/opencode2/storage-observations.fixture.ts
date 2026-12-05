import type { spawnOpencode2 } from "../../src/opencode2-runner/spawn";

type HostLogs = Pick<Awaited<ReturnType<typeof spawnOpencode2>>, "stdout" | "stderr" | "pluginLog">;

export const STORAGE_PHASE_WATCHDOG_MS = 180_000;

export async function storageWatchdog<T>(
	host: HostLogs,
	phase: string,
	run: (signal: AbortSignal) => Promise<T>,
): Promise<T> {
	const controller = new AbortController();
	const watchdog = setTimeout(() => {
		controller.abort(new Error(
			`OpenCode 2 storage watchdog waiting for ${phase}\n` +
			`Magic Context log tail:\n${host.pluginLog().slice(-6000)}\n` +
			`Host stderr tail:\n${host.stderr().slice(-3000)}\n` +
			`Host stdout tail:\n${host.stdout().slice(-3000)}`,
		));
	}, STORAGE_PHASE_WATCHDOG_MS);
	try {
		const stopped = new Promise<never>((_, reject) => {
			controller.signal.addEventListener("abort", () => reject(controller.signal.reason), { once: true });
		});
		return await Promise.race([run(controller.signal), stopped]);
	} finally {
		clearTimeout(watchdog);
	}
}

export function waitForStoragePhase<T>(host: HostLogs, phase: string, read: () => T | undefined) {
	return storageWatchdog(host, phase, (signal) => observeStorage(signal, read));
}

export async function observeStorage<T>(signal: AbortSignal, read: () => T | undefined): Promise<T> {
	for (;;) {
		signal.throwIfAborted();
		const value = read();
		if (value !== undefined) return value;
		await Bun.sleep(25);
	}
}

export function startStorageMigrationBlocker(env: NodeJS.ProcessEnv) {
	// The migration guard needs a live PID. The fixture, not a sleep in the child,
	// decides when that PID stops blocking the migration.
	return Bun.spawn(["bun", "-e", "await new Response(Bun.stdin.stream()).arrayBuffer()"], {
		env,
		stdin: "pipe",
		stdout: "ignore",
		stderr: "ignore",
		windowsHide: true,
	});
}

export function idleAfter<Row extends { id: string; type: string }>(rows: Row[], id: string) {
	const start = rows.findIndex((row) => row.id === id);
	return start < 0 ? undefined : rows.slice(start + 1).find((row) => row.type === "idle");
}

export function waitForManagedStorageTurn(
	host: HostLogs,
	phase: string,
	turn: (signal: AbortSignal) => Promise<boolean>,
) {
	// Unavailable storage is retried on a turn, not by a background timer. Probe
	// with ordinary turns until one is served. The unit test with an injected clock
	// checks the retry interval (packages/plugin/src/v2/hooks/storage-gate.test.ts).
	return storageWatchdog(host, phase, async (signal) => {
		for (;;) {
			signal.throwIfAborted();
			if (await turn(signal)) return;
			await Bun.sleep(250);
		}
	});
}
